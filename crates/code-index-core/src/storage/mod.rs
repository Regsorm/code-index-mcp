mod code_trigrams;
/// Модуль хранилища — SQLite через rusqlite (bundled)
pub mod memory;
pub mod models;
pub mod pool;
pub mod schema;
/// Общая инфраструктура ограниченного поиска: бюджет прохода, счётчики и
/// чтение шапки файла из индекса (#31/#32/#35).
pub mod search_support;

pub use pool::{PoolConfig, PooledStorage, StoragePool};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

use models::*;

pub struct BoundedFileList {
    pub files: Vec<ListedFile>,
    pub usage: search_support::SearchUsage,
    pub complete: bool,
}

type StatFileRow = (
    String,
    String,
    i64,
    String,
    Option<i64>,
    Option<i64>,
    String,
);

/// Reverse the first character of Unicode lowercase mappings. The first
/// character has no preceding cased letter, so contextual final sigma
/// cannot affect it. This includes expansions such as İ and extra spellings
/// such as K, which are missed by calling to_uppercase on the search key.
static CASE_PREFIXES: LazyLock<HashMap<char, Vec<char>>> = LazyLock::new(|| {
    let mut prefixes: HashMap<char, Vec<char>> = HashMap::new();
    for ch in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
        let folded = ch
            .to_lowercase()
            .next()
            .expect("nonempty lowercase mapping");
        if folded != ch {
            prefixes.entry(folded).or_default().push(ch);
        }
    }
    prefixes
});

/// Indexed GLOB ranges that can contain a name with this lowercase initial.
/// The caller still checks the full Unicode-lowercased name.
pub fn case_insensitive_name_globs(first: char) -> Vec<String> {
    if matches!(first, '*' | '?' | '[' | '\0') {
        return vec!["*".to_owned()];
    }
    let mut prefixes = CASE_PREFIXES.get(&first).cloned().unwrap_or_default();
    prefixes.push(first);
    prefixes.sort_unstable();
    prefixes.into_iter().map(|ch| format!("{ch}*")).collect()
}

/// Seek through the binary name index without scanning all names with the
/// same initial. Each step skips every case variant below the actual row.
pub fn bsl_spellings(conn: &Connection, column: &str, name: &str) -> Result<Vec<String>> {
    spellings(conn, column, name, false)
}

/// Написания начала `prefix` у имён столбца: `Модуль.` → `МОДУЛЬ.`, `модуль.`.
/// Сами имена не возвращаются, только начала, как они записаны.
pub fn bsl_prefix_spellings(conn: &Connection, column: &str, prefix: &str) -> Result<Vec<String>> {
    spellings(conn, column, prefix, true)
}

fn spellings(conn: &Connection, column: &str, name: &str, prefix: bool) -> Result<Vec<String>> {
    let sql = match column {
        "caller"=>"SELECT caller FROM calls WHERE caller>=?1 ORDER BY caller LIMIT 1",
        "callee"=>"SELECT callee FROM calls WHERE callee>=?1 ORDER BY callee LIMIT 1",
        "function"=>"SELECT name FROM functions WHERE name>=?1 ORDER BY name LIMIT 1",
        "export"=>"SELECT name FROM exported_procs WHERE repo='default' AND name>=?1 ORDER BY name LIMIT 1",
        // Ключи графа вызовов: `<путь>::<имя>`, `form::…`, `event::…` или голое имя.
        "graph_caller"=>"SELECT caller_proc_key FROM proc_call_graph WHERE repo='default' AND caller_proc_key>=?1 ORDER BY caller_proc_key LIMIT 1",
        "graph_callee"=>"SELECT callee_proc_key FROM proc_call_graph WHERE repo='default' AND callee_proc_key IS NOT NULL AND callee_proc_key>=?1 ORDER BY callee_proc_key LIMIT 1",
        _=>anyhow::bail!("unknown name index"),
    };
    if name.is_empty() {
        return Ok(Vec::new());
    }
    let folded = name.to_lowercase();
    let alphabet: Vec<_> = folded
        .chars()
        .map(|ch| {
            let mut chars = CASE_PREFIXES.get(&ch).cloned().unwrap_or_default();
            chars.push(ch);
            chars.sort_unstable();
            chars
        })
        .collect();
    let mut key: String = alphabet.iter().map(|c| c[0]).collect();
    let mut stmt = conn.prepare_cached(sql)?;
    let mut out = Vec::new();
    while let Some(item) = stmt
        .query_row([&key], |r| r.get::<_, String>(0))
        .optional()?
    {
        if prefix {
            let start: String = item.chars().take(alphabet.len()).collect();
            if start.to_lowercase() == folded {
                out.push(start);
            }
        } else if item.to_lowercase() == folded {
            out.push(item.clone());
        }
        // Compute the smallest variant strictly after this row. If the
        // prefix cannot be extended, increment the last variable position.
        key.clear();
        let mut next = None;
        let mut chars = item.chars();
        for (i, options) in alphabet.iter().enumerate() {
            let Some(ch) = chars.next() else {
                next = Some((i, options[0]));
                break;
            };
            if let Some(&greater) = options.iter().find(|&&c| c > ch) {
                next = Some((i, greater));
            }
            if !options.contains(&ch) {
                break;
            }
            key.push(ch);
        }
        let Some((pos, ch)) = next else {
            break;
        };
        key.truncate(key.char_indices().nth(pos).map_or(key.len(), |(n, _)| n));
        key.push(ch);
        key.extend(alphabet[pos + 1..].iter().map(|c| c[0]));
    }
    out.sort_by_key(|s| s != name);
    Ok(out)
}

/// Путь и дерево вызовов в 1С не зависят от регистра имени (#234); у кода на другом
/// языке в той же базе имена, различающиеся регистром, остаются разными.
#[test]
fn call_path_and_tree_fold_case_only_for_bsl() {
    let storage = Storage::open_in_memory().unwrap();
    storage
        .conn
        .execute_batch(
            "INSERT INTO files (id, path, content_hash, language) VALUES
                 (1, 'a.bsl', 'h', 'bsl'), (2, 'c.js', 'h', 'javascript');
             INSERT INTO functions (file_id, name, line_start, line_end) VALUES
                 (1, 'Начать', 1, 2), (1, 'Средняя', 3, 4), (1, 'Load', 5, 6), (2, 'run', 1, 2);
             INSERT INTO calls (file_id, caller, callee, line) VALUES
                 (1, 'Начать', 'СРЕДНЯЯ', 1), (1, 'Средняя', 'Модуль.ЦЕЛЬ', 3), (2, 'run', 'load', 1);",
        )
        .unwrap();
    let name = |text: &str| storage.bsl_declared_name(text).unwrap();
    assert_eq!(name("НАЧАТЬ"), "Начать");
    assert_eq!(name("СРЕДНЯЯ"), "Средняя");
    assert_eq!(name("модуль.цель"), "Модуль.ЦЕЛЬ");
    assert_eq!(name("load"), "load", "имя из JavaScript не подменяется");
    assert_eq!(name("LOAD"), "Load");
    assert_eq!(name("Нет"), "Нет");
    assert_eq!(
        storage
            .bsl_declared_in_file(1, "начать")
            .unwrap()
            .as_deref(),
        Some("Начать")
    );
    assert_eq!(storage.bsl_declared_in_file(2, "RUN").unwrap(), None);

    let path = |from: &str, to: &str| {
        let node = |text: &str| (name(text), None);
        let found = storage.find_call_path(&node(from), &node(to), 5, None);
        found.unwrap().path.map(|edges| edges.len())
    };
    assert_eq!(path("начать", "средняя"), Some(1));
    assert_eq!(path("Начать", "МОДУЛЬ.цель"), Some(2));
    assert_eq!(path("run", "Load"), None);
    assert_eq!(path("run", "load"), Some(1));

    // Адрес вызова ищется по объявленному имени вызывающей, а не по запросу.
    let bind = |_: i64, caller: &str, callee: &str, _: i64| -> Vec<CallTarget> {
        (caller == "Средняя" && callee == "Модуль.ЦЕЛЬ")
            .then(|| ("Цель".to_string(), "m.bsl".to_string()))
            .into_iter()
            .collect()
    };
    let (edges, _) = storage
        .call_tree_walk("СРЕДНЯЯ", true, 1, 10, &|_, _| Vec::new(), &bind)
        .unwrap();
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].callee, "Цель");
}

/// Определения BSL считаются в любом регистре, у других языков — только точное имя.
#[test]
fn definition_places_fold_case_only_for_bsl() {
    let storage = Storage::open_in_memory().unwrap();
    storage
        .conn
        .execute_batch(
            "INSERT INTO files (id, path, content_hash, language) VALUES
                 (1, 'a.bsl', 'h', 'bsl'), (2, 'b.bsl', 'h', 'bsl'), (3, 'c.js', 'h', 'javascript');
             INSERT INTO functions (file_id, name, line_start, line_end) VALUES
                 (1, 'Delete', 1, 2), (2, 'DELETE', 3, 4), (3, 'delete', 5, 6);",
        )
        .unwrap();
    let files = |name: &str, limit: usize| {
        let (total, places) = storage.definition_places(name, limit).unwrap();
        let files: Vec<i64> = places.iter().map(|place| place.0).collect();
        (total, files)
    };
    assert_eq!(files("Delete", 9), (2, vec![1, 2]));
    // Порядок — по пути файла: он не зависит ни от регистра в запросе, ни от того, в какой
    // очереди файлы попали в индекс.
    assert_eq!(files("delete", 9), (3, vec![1, 2, 3]));
    assert_eq!(files("DELETE", 9), (2, vec![1, 2]));
    assert_eq!(files("Delete", 1), (2, vec![1]));
    assert_eq!(files("Нет", 9), (0, vec![]));
}

#[test]
fn bsl_spelling_seek_skips_prefixes_and_unrelated_names() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE calls(callee TEXT); CREATE INDEX by_name ON calls(callee);")
        .unwrap();
    for word in [
        "AL",
        "ALPHA.RU",
        "ALPHA.RUN",
        "ALPHA.RUNNER",
        "Alpha.RuN",
        "Alpha.RuN",
        "alphA.rUn",
        "alpha.ruN",
        "alpha.runA",
        "ПрИвЕт",
        "ПРИВЕТ",
    ] {
        conn.execute("INSERT INTO calls VALUES(?)", [word]).unwrap();
    }
    assert_eq!(
        bsl_spellings(&conn, "callee", "alpha.run").unwrap(),
        ["ALPHA.RUN", "Alpha.RuN", "alphA.rUn", "alpha.ruN"]
    );
    assert_eq!(
        bsl_spellings(&conn, "callee", "привет").unwrap(),
        ["ПРИВЕТ", "ПрИвЕт"]
    );
    assert!(bsl_spellings(&conn, "callee", "absent").unwrap().is_empty());
    assert_eq!(
        bsl_prefix_spellings(&conn, "callee", "alpha.").unwrap(),
        ["alpha.", "ALPHA.", "Alpha.", "alphA."]
    );
    assert!(bsl_prefix_spellings(&conn, "callee", "beta.")
        .unwrap()
        .is_empty());
}

pub struct ReadFileOptions {
    pub line_start: Option<usize>,
    pub line_end: Option<usize>,
    pub soft_cap_lines: usize,
    pub soft_cap_bytes: usize,
    pub hard_cap_bytes: usize,
    pub size_limit_bytes: Option<i64>,
}

impl ReadFileOptions {
    pub fn new(
        line_start: Option<usize>,
        line_end: Option<usize>,
        soft_cap_lines: usize,
        soft_cap_bytes: usize,
        hard_cap_bytes: usize,
        size_limit_bytes: Option<i64>,
    ) -> Self {
        Self {
            line_start,
            line_end,
            soft_cap_lines,
            soft_cap_bytes,
            hard_cap_bytes,
            size_limit_bytes,
        }
    }
}

pub struct GrepBodyOptions<'a> {
    pub pattern: Option<&'a str>,
    pub regex_pattern: Option<&'a str>,
    pub language: Option<&'a str>,
    pub path_glob: Option<&'a str>,
    pub limit: usize,
    /// Сколько записей пропустить: они отданы прежними страницами.
    pub offset: usize,
    pub context_lines: usize,
    pub max_total_bytes: usize,
}

/// Ёмкость кэша подготовленных запросов соединения. Горячий путь записи —
/// это ~15 разных INSERT/SELECT, повторяемых на КАЖДЫЙ файл; при дефолтной
/// ёмкости (16) кэш вытесняется и SQL разбирается заново десятки тысяч раз.
fn set_stmt_cache(conn: &Connection) {
    conn.set_prepared_statement_cache_capacity(64);
}

/// Зарегистрировать scalar-функцию REGEXP для поддержки оператора REGEXP в SQL.
/// Использует crate `regex` — никаких внешних расширений SQLite не нужно.
/// Кеширует скомпилированный Regex через RefCell — компиляция один раз за запрос.
fn register_regexp(conn: &Connection) -> Result<()> {
    use rusqlite::functions::FunctionFlags;
    use rusqlite::types::ValueRef;
    use std::borrow::Cow;
    use std::cell::RefCell;

    // Кеш: (паттерн, скомпилированный Regex)
    let cache: RefCell<Option<(String, regex::Regex)>> = RefCell::new(None);

    conn.create_scalar_function(
        "regexp",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        move |ctx| {
            let pattern: String = ctx.get(0)?;
            // Проверка UTF-8 из std на кириллице идёт побайтово и занимала больше
            // времени, чем само выражение, а копия тела не нужна вовсе.
            let text: Cow<str> = match ctx.get_raw(1) {
                ValueRef::Text(raw) => match simdutf8::basic::from_utf8(raw) {
                    Ok(text) => text.into(),
                    // Ошибку чтения даёт тот же путь, что и раньше.
                    Err(_) => ctx.get::<String>(1)?.into(),
                },
                _ => ctx.get::<String>(1)?.into(),
            };
            // H-2: тело с окончаниями строк CRLF. Здесь выражение применяется к
            // тексту ЦЕЛИКОМ (отсев), а построчный поиск выше идёт по строкам из
            // `lines()`, где `\r` уже убран. В многострочном режиме `$` совпадает
            // прямо перед `\n`, а там стоит `\r` — тело отсеивалось целиком, и
            // поиск молча давал ноль. Нормализуем; копия делается, только если
            // возврат каретки реально есть.
            let text = if memchr::memchr(b'\r', text.as_bytes()).is_some() {
                text.replace("\r\n", "\n").into()
            } else {
                text
            };

            let mut cached = cache.borrow_mut();
            let re = match cached.as_ref() {
                Some((p, re)) if *p == pattern => re,
                _ => {
                    // UserFunctionError, не InvalidParameterName: последний печатался
                    // как «Invalid parameter name: regex parse error…» и сбивал
                    // агента (выглядело как неверное ИМЯ параметра, а не regex).
                    // Многострочный режим обязателен: REGEXP отсеивает тела
                    // функций целиком, а поиск по ним потом идёт построчно. Без
                    // него `^`/`$` привязаны к границам всего тела, и отсев
                    // выбрасывает тела, где построчный поиск нашёл бы совпадение
                    // (M-10).
                    let new_re = regex::RegexBuilder::new(&pattern)
                        .multi_line(true)
                        .build()
                        .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
                    *cached = Some((pattern, new_re));
                    &cached.as_ref().unwrap().1
                }
            };
            Ok(re.is_match(&text))
        },
    )
    .context("Не удалось зарегистрировать REGEXP")?;
    Ok(())
}

/// Зарегистрировать Unicode-aware `lower()`/`upper()`, перекрыв встроенные
/// ASCII-only версии SQLite. Без этого срез по русским именам метаданных
/// через `lower()` пуст: SQLite `lower('ЭДО')` = `'ЭДО'` (понижается только
/// латиница), поэтому `WHERE lower(name) LIKE '%эдо%'` ничего не находит.
/// Нормализация та же, что у `*_key`-колонок графа (Rust `String::to_lowercase`).
fn register_unicode_case(conn: &Connection) -> Result<()> {
    use rusqlite::functions::{Context, FunctionFlags};
    use rusqlite::types::ValueRef;

    // Привести значение к строке (как встроенный lower/upper: NULL → NULL,
    // текст/число/blob → текстовое представление) и сложить регистр по Unicode.
    fn fold(ctx: &Context<'_>, upper: bool) -> rusqlite::Result<Option<String>> {
        let s = match ctx.get_raw(0) {
            ValueRef::Null => return Ok(None),
            ValueRef::Text(b) | ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
            ValueRef::Integer(i) => i.to_string(),
            ValueRef::Real(f) => f.to_string(),
        };
        Ok(Some(if upper {
            s.to_uppercase()
        } else {
            s.to_lowercase()
        }))
    }

    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("lower", 1, flags, |ctx| fold(ctx, false))
        .context("Не удалось зарегистрировать Unicode lower()")?;
    conn.create_scalar_function("upper", 1, flags, |ctx| fold(ctx, true))
        .context("Не удалось зарегистрировать Unicode upper()")?;
    Ok(())
}

/// Зарегистрировать все кастомные SQL-функции на соединении: оператор REGEXP
/// + Unicode-aware `lower()`/`upper()`. Вызывается на каждом открытии БД
///
/// (file / readonly / in-memory / auto), чтобы и MCP-tools, и `bsl_sql`
/// видели одинаковую семантику.
fn register_sql_functions(conn: &Connection) -> Result<()> {
    // Load the small Unicode table once during connection setup.
    LazyLock::force(&CASE_PREFIXES);
    register_regexp(conn)?;
    register_unicode_case(conn)?;
    conn.create_scalar_function(
        "unicode_nfc",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8
            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC
            | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
        |ctx| {
            let value: String = ctx.get(0)?;
            Ok(value.nfc().collect::<String>())
        },
    )?;
    Ok(())
}

/// Основная структура хранилища — обёртка над SQLite-соединением
pub struct Storage {
    conn: Connection,
    code_trigrams_enabled: bool,
    /// База собрана в оперативной памяти и на диске её ещё нет.
    ///
    /// От этого зависит, нужен ли сброс на диск в конце работы. Для базы,
    /// которая и так лежит на диске, сброс — копирование файла самого в себя:
    /// замер на типовой торговой конфигурации дал 21,8 с, 8 ГБ лишней записи и
    /// журнал, разросшийся до 4,3 ГБ. Признак несёт сам объект, потому что
    /// снаружи режим известен только тому, кто базу открывал.
    in_memory: bool,
    /// Какой файл открыт, см. [`file_id`]. `None` — база в памяти.
    file_id: Option<(u64, u64)>,
}

/// Признаки содержимого, которые определяются один раз при индексации.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileMarks {
    /// Часть байтов файла заменена на U+FFFD: он не в UTF-8 (#211).
    pub lossy: bool,
    /// Шапка объявляет файл производным (#196).
    pub derived: Option<Box<search_support::DerivedHeader>>,
}

impl FileMarks {
    /// Признаки текста, который записывается в индекс с языком `language`.
    pub fn of(content: &str, language: &str) -> Self {
        Self {
            lossy: crate::indexer::hasher::is_lossy(content),
            derived: search_support::detect_derived_header(content, language).map(Box::new),
        }
    }

    fn is_empty(&self) -> bool {
        !self.lossy && self.derived.is_none()
    }
}

/// Устройство и inode файла: открытую базу могли удалить или подменить, а
/// соединение продолжает работать с прежним файлом (#214). В Windows открытый
/// SQLite файл удалить нельзя, поэтому различать нечего.
fn file_id(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Исход поиска пути в графе вызовов ([`Storage::find_call_path`]).
///
/// Голого `Option` мало: обход в ширину прерывается и по потолку узлов, и по
/// заданной глубине, а наружу это выглядело одинаково — «пути нет». Признаки
/// позволяют слою выдачи сказать «не досмотрели» вместо утверждения об
/// отсутствии связи.
pub struct CallPathOutcome {
    /// Цепочка рёбер `from → to`; `None` — путь не найден.
    pub path: Option<Vec<CallEdge>>,
    /// Обход упёрся в потолок уникальных узлов.
    pub nodes_capped: bool,
    /// Были узлы, которые не разворачивали из-за заданной глубины.
    pub depth_exhausted: bool,
}

/// Расхождение версии данных базы с версией текущего бинарника.
///
/// `stale` — строго `built < current`, а не `!=`: база, собранная бинарником
/// НОВЕЕ (откат версии), предупреждением не помечается — команда `--force` там
/// ничего не чинит.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct DataVersionStatus {
    /// Версия данных, которой собрана база. `0` — номер не проставлен.
    pub built: u32,
    /// Версия данных текущего бинарника.
    pub current: u32,
    /// Часть данных в базе собрана прежней версией.
    pub stale: bool,
}

/// Сколько строк выборки grep читает за раз перед параллельной распаковкой.
const PREFETCH_ROWS: usize = 256;
/// Потолок сжатых байт одной такой порции.
const PREFETCH_COMPRESSED_BYTES: usize = 4 * 1024 * 1024;
/// Потолок распакованных байт порции: распакованный текст всей порции
/// держится в памяти до учёта, а хорошо сжимаемые файлы не упираются в
/// потолок сжатых байт.
const PREFETCH_DECODED_BYTES: usize = 64 * 1024 * 1024;

/// Размер распакованного содержимого по шапке кадра zstd, не больше `limit`.
/// Без размера в шапке — `limit`: такая строка закрывает порцию.
fn frame_decoded_len(blob: &[u8], limit: usize) -> usize {
    match zstd::zstd_safe::get_frame_content_size(blob) {
        Ok(Some(size)) => usize::try_from(size).unwrap_or(usize::MAX).min(limit),
        _ => limit,
    }
}

/// Строка выборки grep до распаковки.
struct PrefetchRow {
    path: String,
    blob: Option<Vec<u8>>,
    oversize: bool,
    errors: RowFieldErrors,
}

/// Ошибки чтения полей строки. Строка читается заранее, а ошибка поднимается
/// там же, где её поднимал последовательный проход: если бюджет кончился раньше,
/// до этой строки он не доходил и ошибки не было.
#[derive(Default)]
struct RowFieldErrors {
    /// Путь: сразу после проверок числа файлов и совпадений.
    path: Option<anyhow::Error>,
    /// Содержимое: после записи пути в `dependent_files`.
    blob: Option<anyhow::Error>,
    /// Признак oversize: после проверок сжатых и распакованных байт.
    oversize: Option<anyhow::Error>,
}

impl RowFieldErrors {
    fn any(&self) -> bool {
        self.path.is_some() || self.blob.is_some() || self.oversize.is_some()
    }
}

impl PrefetchRow {
    fn read(row: &rusqlite::Row<'_>) -> Self {
        let mut errors = RowFieldErrors::default();
        let path = row.get::<_, String>(0).unwrap_or_else(|e| {
            errors.path = Some(e.into());
            String::new()
        });
        let blob = (|| -> Result<Option<Vec<u8>>> {
            Ok(row.get_ref(1)?.as_blob_or_null()?.map(<[u8]>::to_vec))
        })()
        .unwrap_or_else(|e| {
            errors.blob = Some(e);
            None
        });
        let oversize = row.get::<_, i64>(2).map_or_else(
            |e| {
                errors.oversize = Some(e.into());
                false
            },
            |v| v != 0,
        );
        Self {
            path,
            blob,
            oversize,
            errors,
        }
    }
}

/// Можно ли искать строки с совпадением по тексту целиком. `\\A`, `\\z` и снятый
/// флаг `m` привязаны к краям текста: у отдельной строки они сработали бы, а в
/// тексте нет.
fn matches_lines_in_place(pattern: &str) -> bool {
    let clears_multi_line = pattern.split("(?").skip(1).any(|flags| {
        let flags = flags.split([')', ':', '<']).next().unwrap_or_default();
        flags
            .split_once('-')
            .is_some_and(|(_, off)| off.contains('m'))
    });
    !(clears_multi_line || pattern.contains(r"\A") || pattern.contains(r"\z"))
}

/// Строки текста, подходящие под выражение по отдельности, по порядку: номер с нуля
/// и сама строка. То же, что проверка каждой из `content.lines()`, но строки между
/// совпадениями пропускаются: в модуле на 8 МБ их сотни тысяч.
struct MatchingLines<'a> {
    content: &'a str,
    compiled: &'a regex::Regex,
    /// Начало очередной строки и её номер.
    at: usize,
    number: usize,
    in_place: bool,
}

impl<'a> MatchingLines<'a> {
    fn new(content: &'a str, compiled: &'a regex::Regex, in_place: bool) -> Self {
        MatchingLines {
            content,
            compiled,
            at: 0,
            number: 0,
            // `lines()` отбрасывает `\r` в конце строки, а в тексте он мешает `$`.
            in_place: in_place && !content.contains("\r\n"),
        }
    }
}

impl<'a> Iterator for MatchingLines<'a> {
    type Item = (usize, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        while self.at < self.content.len() {
            if self.in_place {
                // До первого совпадения в тексте подходящих строк нет.
                let found = self.compiled.find_at(self.content, self.at)?;
                let skipped = &self.content[self.at..found.start()];
                if let Some(end) = skipped.rfind('\n') {
                    self.number += skipped.bytes().filter(|b| *b == b'\n').count();
                    self.at += end + 1;
                }
                // Совпадение на несколько строк пришлось бы искать заново с каждой из них.
                self.in_place = !found.as_str().contains('\n');
                if self.at >= self.content.len() {
                    return None;
                }
            }
            let rest = &self.content[self.at..];
            let (line, next) = match rest.find('\n') {
                Some(end) => (&rest[..end], end + 1),
                None => (rest, rest.len()),
            };
            let ended = next > line.len();
            let line = line.strip_suffix('\r').filter(|_| ended).unwrap_or(line);
            let number = self.number;
            self.at += next;
            self.number += 1;
            if self.compiled.is_match(line) {
                return Some((number, line));
            }
        }
        None
    }
}

#[test]
fn matching_lines_are_the_same_as_line_by_line() {
    let texts = [
        "",
        "\n",
        "a\n",
        "a\n\nb",
        "\n\na b\n\n",
        "x\r\ny a\r\n",
        "a\r",
        "Процедура А()\n\tБ();\nКонецПроцедуры\n\nаб\nаБ\n",
        "if a\n  b\nend\nif a b end\n",
    ];
    let patterns = [
        "a",
        "^$",
        "^",
        "$",
        "^a",
        "b$",
        r"a\s+b",
        r"a[\s\S]*b",
        r"\Aa",
        r"b\z",
        "(?-m)^a",
        "(?-m:b$)",
        "(?i)аб",
        r"\bБ\b",
        "",
        r"\n",
        r"\s",
        "[^a]",
        "нет",
    ];
    for pattern in patterns {
        let compiled = regex::RegexBuilder::new(pattern)
            .multi_line(true)
            .build()
            .unwrap();
        let in_place = matches_lines_in_place(pattern);
        for text in texts {
            let plain: Vec<_> = text
                .lines()
                .enumerate()
                .filter(|(_, line)| compiled.is_match(line))
                .collect();
            let found: Vec<_> = MatchingLines::new(text, &compiled, in_place).collect();
            assert_eq!(found, plain, "{pattern:?} в {text:?}");
        }
    }
    assert!(matches_lines_in_place("(?i)a") && !matches_lines_in_place("(?i-m)a"));
}

/// Файл выборки grep, распакованный и проверенный regex заранее, до учёта бюджета.
struct PrefetchedFile {
    path: String,
    compressed: usize,
    body: PrefetchedBody,
    errors: RowFieldErrors,
}

enum PrefetchedBody {
    /// Файл сверх лимита размера: содержимого в индексе нет.
    Oversize,
    /// В строке нет сжатого содержимого.
    Missing,
    Decoded {
        /// Сколько байт выдал декодер (не больше потолка распаковки).
        decoded_len: usize,
        /// Длина без BOM до замены переводов строк и сам текст; `None` — файл не читается.
        /// Текст нужен только файлу с совпадением: у остальных он может быть пустым.
        content: Option<(usize, String)>,
        has_match: bool,
        /// Сжатое содержимое, если распаковать его не удалось.
        failed_blob: Option<Vec<u8>>,
    },
}

/// Сколько байт отдаёт декодер с пределом `limit`, в том числе до ошибки.
fn decoded_prefix_len(blob: &[u8], limit: usize) -> usize {
    use std::io::Read;
    let mut decoded = Vec::new();
    if let Ok(decoder) = zstd::stream::read::Decoder::new(blob) {
        let _ = decoder.take(limit as u64).read_to_end(&mut decoded);
    }
    decoded.len()
}

/// Буферы потока распаковки grep крупнее этого не держатся до следующего файла.
const GREP_DECODE_KEEP_BYTES: usize = 1024 * 1024;

/// Контекст zstd и буферы одного потока Rayon, общие для всех файлов, которые
/// он распаковывает.
struct GrepDecodeState {
    decompressor: zstd::bulk::Decompressor<'static>,
    decoded: Vec<u8>,
    text: String,
}

thread_local! {
    static GREP_DECODE: std::cell::RefCell<Option<GrepDecodeState>> =
        const { std::cell::RefCell::new(None) };
}

/// Распаковка кадра, в шапке которого записан размер содержимого, в буферы
/// потока. Новый контекст zstd и новые буферы на каждый файл в десятке потоков
/// разом упирались в кучу процесса: проход замедлялся от вызова к вызову.
/// Текст наружу копируется, только если в нём есть совпадение.
/// `None` — размер не записан или не меньше потолка, либо кадр не распаковался:
/// такой файл идёт потоковым декодером, от которого зависит и расход бюджета
/// на повреждённом содержимом.
fn decode_sized_frame(
    blob: &[u8],
    max_decoded: usize,
    compiled: &regex::Regex,
) -> Option<PrefetchedBody> {
    let size = usize::try_from(zstd::zstd_safe::get_frame_content_size(blob).ok()??).ok()?;
    if size >= max_decoded {
        return None;
    }
    GREP_DECODE.with(|state| {
        let mut state = state.borrow_mut();
        if state.is_none() {
            *state = Some(GrepDecodeState {
                decompressor: zstd::bulk::Decompressor::new().ok()?,
                decoded: Vec::new(),
                text: String::new(),
            });
        }
        let GrepDecodeState {
            decompressor,
            decoded,
            text,
        } = state.as_mut()?;
        decoded.clear();
        decoded.reserve(size);
        let body = decompressor
            .decompress_to_buffer(blob, decoded)
            .ok()
            .filter(|_| decoded.len() < max_decoded)
            .map(|_| {
                let mut has_match = false;
                let content = simdutf8::basic::from_utf8(decoded).ok().map(|raw| {
                    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
                    text.clear();
                    let mut last = 0;
                    for at in memchr::memmem::find_iter(raw.as_bytes(), b"\r\n") {
                        text.push_str(&raw[last..at]);
                        last = at + 1;
                    }
                    text.push_str(&raw[last..]);
                    has_match = compiled.is_match(text);
                    let text = if has_match {
                        text.clone()
                    } else {
                        String::new()
                    };
                    (raw.len(), text)
                });
                PrefetchedBody::Decoded {
                    decoded_len: decoded.len(),
                    content,
                    has_match,
                    failed_blob: None,
                }
            });
        if decoded.capacity() > GREP_DECODE_KEEP_BYTES {
            *decoded = Vec::new();
        }
        if text.capacity() > GREP_DECODE_KEEP_BYTES {
            *text = String::new();
        }
        body
    })
}

impl PrefetchedFile {
    fn decode(row: PrefetchRow, max_decoded: usize, compiled: &regex::Regex) -> Self {
        use std::io::Read;
        let PrefetchRow {
            path,
            blob,
            oversize,
            errors,
        } = row;
        let compressed = blob.as_ref().map_or(0, Vec::len);
        // До содержимого строки с ошибкой чтения учёт не дойдёт.
        let blob = blob.filter(|_| !errors.any());
        if let Some(body) = blob
            .as_deref()
            .filter(|_| !oversize)
            .and_then(|blob| decode_sized_frame(blob, max_decoded, compiled))
        {
            return Self {
                path,
                compressed,
                body,
                errors,
            };
        }
        let body = match blob {
            _ if oversize => PrefetchedBody::Oversize,
            None => PrefetchedBody::Missing,
            Some(blob) => {
                let mut decoded = Vec::new();
                let decoded_ok = match zstd::stream::read::Decoder::new(blob.as_slice()) {
                    Ok(decoder) => decoder
                        .take(max_decoded as u64)
                        .read_to_end(&mut decoded)
                        .is_ok(),
                    Err(_) => false,
                };
                let decoded_len = decoded.len();
                let content = (decoded_ok && decoded_len < max_decoded)
                    .then(|| text_without_bom(decoded).ok())
                    .flatten()
                    .map(|text| (text.len(), normalize_grep_line_endings(text)));
                let has_match = content
                    .as_ref()
                    .is_some_and(|(_, text)| compiled.is_match(text));
                PrefetchedBody::Decoded {
                    decoded_len,
                    content,
                    has_match,
                    failed_blob: (!decoded_ok).then_some(blob),
                }
            }
        };
        Self {
            path,
            compressed,
            body,
            errors,
        }
    }
}

/// Адрес вызова в дереве: имя процедуры и путь файла её определения.
pub type CallTarget = (String, String);

/// Адреса вызовов одной процедуры, которые знает граф языка: вызов, как записан, →
/// определения. Одно написание (`Модуль.Метод` через переменную) на разных строках
/// бывает вызовом разных процедур, и у одного вызова их бывает несколько — по одной
/// на ветку, в которой переменной присвоен модуль.
#[derive(Default, Debug)]
pub struct BoundCallees {
    known: std::collections::HashMap<String, Vec<BoundCallee>>,
    /// Вызовы, которые граф хранит без адреса.
    unresolved: std::collections::HashSet<String>,
    /// Граф построен и правила языка полны: чего в нём нет, того искать по имени нельзя.
    pub complete: bool,
}

#[derive(Debug)]
struct BoundCallee {
    /// Строки вызовов; `None` — все вызовы с этим написанием.
    lines: Option<Vec<i64>>,
    target: CallTarget,
}

impl BoundCallees {
    /// Вызов `written` на строках `lines` ведёт в процедуру `name` файла `path`.
    pub fn insert(&mut self, written: String, lines: Option<Vec<i64>>, path: &str, name: &str) {
        let target = (name.to_string(), path.to_string());
        self.known
            .entry(written)
            .or_default()
            .push(BoundCallee { lines, target });
    }

    /// Вызов `written` есть в графе, но адреса у него нет.
    pub fn insert_unresolved(&mut self, written: String) {
        self.unresolved.insert(written);
    }

    /// Граф построен, а адреса у вызова нет, и искать определение по имени нельзя.
    /// Без имени модуля — это функция платформы. `Приёмник.Метод`, которого в графе
    /// нет вовсе, — метод параметра или переменной, даже если так же называется
    /// общий модуль.
    pub fn is_foreign(&self, written: &str) -> bool {
        self.complete
            && !self.known.contains_key(written)
            && !(written.contains('.') && self.unresolved.contains(written))
    }

    /// Все известные адреса.
    pub fn targets(&self) -> impl Iterator<Item = &CallTarget> {
        self.known.values().flatten().map(|b| &b.target)
    }

    /// Куда ведёт вызов `written` на строке `line`.
    pub fn at(&self, written: &str, line: i64) -> Vec<CallTarget> {
        let known = self.known.get(written).into_iter().flatten();
        let mut out: Vec<CallTarget> = known
            .filter(|b| b.lines.as_ref().is_none_or(|lines| lines.contains(&line)))
            .map(|b| b.target.clone())
            .collect();
        out.sort_by(|a, b| (&a.1, &a.0).cmp(&(&b.1, &b.0)));
        out
    }
}

/// Узел обхода графа вызовов: имя и файл определения. Без файла — все функции с
/// этим именем.
pub type CallNode = (String, Option<i64>);

/// Вызов, от которого [`Storage::find_call_path_with`] идёт дальше.
pub struct CallSite<'a> {
    pub file_id: i64,
    pub caller: &'a str,
    /// Вызов как записан, у 1С — с приёмником.
    pub callee: &'a str,
    pub line: i64,
}

/// Кто вызывает цель пути напрямую. Обход без этого списка раскрывал последний
/// уровень — десятки тысяч функций — только ради проверки, не вызывают ли они цель.
#[derive(Default)]
pub struct DirectCallers {
    nodes: std::collections::HashSet<CallNode>,
    names: std::collections::HashSet<String>,
}

impl DirectCallers {
    pub fn add(&mut self, name: String, file_id: i64) {
        if !self.names.contains(&name) {
            self.names.insert(name.clone());
        }
        self.nodes.insert((name, Some(file_id)));
    }

    fn contains(&self, node: &CallNode) -> bool {
        match node.1 {
            Some(_) => self.nodes.contains(node),
            None => self.names.contains(&node.0),
        }
    }
}

/// Куда ведёт вызов (#177).
pub enum CallStep {
    /// Определение: имя, файл. `false` — вызвана могла быть и другая функция с этим
    /// именем, поэтому «пути нет» надо перепроверить вторым проходом.
    Definition(String, i64, bool),
    /// Один вызов ведёт в несколько определений: имя, файл.
    Definitions(Vec<(String, i64)>),
    /// Функций с этим именем несколько, и какая вызвана — неизвестно.
    Namesakes,
    /// Определений с этим именем нет, спутать не с чем: дальше идём по имени.
    Name,
    /// Вызов не привязан к определению, дальше пути нет.
    Leaf,
}

/// Место определения функции: `(file_id, строка, qualified_name)`.
pub type DefinitionPlace = (i64, i64, Option<String>);

/// Со стольких определений [`Storage::definition_places`] ищет первые по индексу пути.
const MANY_DEFINITIONS: usize = if cfg!(test) { 2 } else { 2500 };

/// Все ли упоминания `name` в строке `line` (с единицы) стоят без приёмника: `save()`,
/// а не `db.save()`. Имени в строке нет (вызов разнесён по строкам) или нет самого
/// текста — `false`: утверждать нечего.
fn called_without_receiver(source: Option<&str>, line: i64, name: &str) -> bool {
    let Some(text) = source.and_then(|s| s.lines().nth(usize::try_from(line - 1).ok()?)) else {
        return false;
    };
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut calls = text.match_indices(name).filter_map(|(at, _)| {
        let (before, after) = (&text[..at], &text[at + name.len()..]);
        let whole = !before.ends_with(word) && !after.starts_with(word);
        whole.then(|| before.trim_end())
    });
    let bare = |before: &str| ![".", "->", "::"].iter().any(|r| before.ends_with(r));
    calls.next().is_some_and(bare) && calls.all(bare)
}

fn normalize_grep_line_endings(text: String) -> String {
    text.replace("\r\n", "\n")
}

/// Сколько рёбер дерева вызовов можно пролистать. На одну страницу — не больше 5000.
const CALL_TREE_MAX_EDGES: i64 = 50_000;

/// Сколько записей по релевантности просматривает поиск с отбором по пути.
const RANKED_SCAN_CAP: usize = 50_000;

/// После скольких проверок пути ранжированный поиск переходит к записям файлов под ним
/// ([`Storage::ranked_ids_in_path`]).
const RANKED_CHECKS: usize = if cfg!(test) { 5 } else { 500 };

/// Число для SQL: `usize::MAX` не становится отрицательным.
fn sql_int(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Что ранжирует [`Storage::ranked_ids_in_path`].
#[derive(Debug, Clone, Copy)]
pub(crate) enum RankedKind {
    Functions,
    Classes,
}

impl RankedKind {
    /// Полнотекстовый индекс, веса его столбцов и таблица со столбцом `file_id`.
    fn parts(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Functions => ("fts_functions", "10.0, 5.0, 2.0, 1.0", "functions"),
            Self::Classes => ("fts_classes", "10.0, 2.0, 1.0", "classes"),
        }
    }
}

impl Storage {
    /// Resolve a user-supplied path without changing stored or on-disk names.
    /// Exact paths take precedence; ambiguous canonical equivalents are rejected.
    pub fn resolve_user_path(&self, path: &str) -> Result<Option<String>> {
        let path = strip_current_dir(path);
        let matched = self.resolve_indexed_path(path)?;
        if matched.is_some() || !path.contains('\\') {
            return Ok(matched);
        }
        self.resolve_indexed_path(&path.replace('\\', "/"))
    }

    /// Номер файла по пути в том виде, как его присылают инструменты.
    pub fn file_id_by_user_path(&self, path: &str) -> Result<Option<i64>> {
        let Some(path) = self.resolve_user_path(path)? else {
            return Ok(None);
        };
        Ok(self
            .conn
            .query_row("SELECT id FROM files WHERE path = ?1", [path], |r| r.get(0))
            .optional()?)
    }

    fn resolve_indexed_path(&self, path: &str) -> Result<Option<String>> {
        let exact: Option<String> = self
            .conn
            .query_row(
                "SELECT path FROM files WHERE path = ?1",
                params![path],
                |r| r.get(0),
            )
            .optional()?;
        if exact.is_some() {
            return Ok(exact);
        }
        let normalized: String = path.nfc().collect();
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM files WHERE unicode_nfc(path) = ?1 LIMIT 2")?;
        let matches = stmt
            .query_map(params![normalized], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        match matches.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one.clone())),
            _ => anyhow::bail!(
                "Unicode-эквивалентному пути соответствуют несколько файлов; укажите точное имя"
            ),
        }
    }
    // ── Конструкторы ────────────────────────────────────────────────────────

    /// Открыть (или создать) файловую базу данных
    pub fn open_file(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("Не удалось открыть БД: {}", path.display()))?;
        register_sql_functions(&conn)?;
        schema::initialize(&conn).context("Ошибка инициализации схемы БД")?;
        set_stmt_cache(&conn);
        Ok(Self {
            code_trigrams_enabled: code_trigrams::ready_for_writes(&conn),
            conn,
            in_memory: false,
            file_id: file_id(path),
        })
    }

    /// Собрана ли база в оперативной памяти. `false` — она уже на диске, и
    /// сброс на диск для неё не нужен (см. поле `in_memory`).
    pub fn is_in_memory(&self) -> bool {
        self.in_memory
    }

    /// На месте `path` лежит уже другой файл, а не тот, что открыт.
    pub fn file_replaced(&self, path: &Path) -> bool {
        self.file_id
            .zip(file_id(path))
            .is_some_and(|(opened, now)| opened != now)
    }

    /// Открытого файла по пути `path` больше нет: удалён или подменён.
    pub fn file_lost(&self, path: &Path) -> bool {
        !self.in_memory && (self.file_replaced(path) || !path.exists())
    }

    /// Применить дополнительный DDL (CREATE TABLE/INDEX/...) поверх базовой
    /// схемы. Используется расширениями (например, `bsl_extension`) для
    /// добавления специфичных таблиц при первом открытии БД репо с
    /// `language = "bsl"`.
    ///
    /// `extensions` — массив SQL-batch'ей, выполняется последовательно.
    /// Каждый batch может содержать несколько statement'ов через `;`.
    /// Все DDL должны быть идемпотентными (`IF NOT EXISTS`) — функция
    /// безопасно вызывается на каждый open, даже если таблицы уже есть.
    pub fn apply_schema_extensions(&self, extensions: &[&str]) -> Result<()> {
        for ddl in extensions {
            self.conn
                .execute_batch(ddl)
                .with_context(|| format!("DDL-расширение схемы упало: {}", ddl))?;
        }
        Ok(())
    }

    /// Прямой доступ к низкоуровневому SQLite-соединению для расширений.
    /// Используется реализациями `LanguageProcessor::index_extras` —
    /// каждое расширение работает со своими таблицами и пишет напрямую
    /// (BEGIN/COMMIT, prepared statement'ы), а не через хелперы Storage.
    /// Прямые INSERT/UPDATE/DELETE — на ответственности расширения.
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Включить затирание освобождаемых SQLite-ячеек перед очисткой копии.
    pub fn set_secure_delete(&self, on: bool) -> Result<()> {
        self.conn.execute_batch(if on {
            "PRAGMA secure_delete=ON;"
        } else {
            "PRAGMA secure_delete=OFF;"
        })?;
        Ok(())
    }

    /// Слить старые сегменты каждой FTS5-таблицы, включая таблицы расширений.
    pub fn optimize_fts_tables(&self) -> Result<usize> {
        let mut stmt = self.conn.prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND sql LIKE '%USING fts5%' COLLATE NOCASE",
        )?;
        let names = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for name in &names {
            let quoted = name.replace('"', "\"\"");
            self.conn.execute(
                &format!("INSERT INTO \"{quoted}\"(\"{quoted}\") VALUES ('optimize')"),
                [],
            )?;
        }
        Ok(names.len())
    }

    /// Открыть БД только для чтения — не пишет в БД, не блокирует.
    /// Используется CLI-командами для параллельной работы с MCP-демоном.
    pub fn open_file_readonly(path: &Path) -> Result<Self> {
        // До открытия: подмену между двумя действиями заметит следующая проверка.
        let file_id = file_id(path);
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .with_context(|| format!("Не удалось открыть БД (readonly): {}", path.display()))?;
        schema::initialize_readonly(&conn).context("Ошибка инициализации readonly-схемы")?;
        register_sql_functions(&conn)?;
        Ok(Self {
            code_trigrams_enabled: false,
            conn,
            in_memory: false,
            file_id,
        })
    }

    /// Открыть базу данных в памяти (используется в тестах)
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("Не удалось создать in-memory БД")?;
        register_sql_functions(&conn)?;
        schema::initialize(&conn).context("Ошибка инициализации схемы in-memory БД")?;
        set_stmt_cache(&conn);
        Ok(Self {
            code_trigrams_enabled: false,
            conn,
            in_memory: true,
            file_id: None,
        })
    }

    /// Открыть хранилище с автоопределением режима (in-memory или disk).
    ///
    /// Если выбран режим InMemory и файл БД существует — данные загружаются
    /// из файла в память через SQLite Backup API. Если файл не существует —
    /// создаётся чистая in-memory БД.
    pub fn open_auto(db_path: &Path, storage_config: &memory::StorageConfig) -> Result<Self> {
        let mode = memory::determine_storage_mode(storage_config, db_path);

        match mode {
            memory::StorageMode::InMemory => {
                eprintln!("[storage] Режим: in-memory (БД загружена в RAM)");

                if db_path.exists() {
                    // Загрузить данные с диска в память через backup API
                    let disk_conn = Connection::open(db_path).with_context(|| {
                        format!("Не удалось открыть файл БД: {}", db_path.display())
                    })?;
                    let mut memory_conn =
                        Connection::open_in_memory().context("Не удалось создать in-memory БД")?;

                    // Копируем disk → memory (Backup::new(src, &mut dst))
                    {
                        let backup = rusqlite::backup::Backup::new(&disk_conn, &mut memory_conn)
                            .context("Не удалось инициализировать backup disk→memory")?;
                        backup
                            .run_to_completion(100, std::time::Duration::from_millis(0), None)
                            .context("Ошибка при копировании БД disk→memory")?;
                    }

                    // H-1: настройки соединения. У этого пути их не выставляли
                    // вовсе — в отличие от `schema::initialize`. Журнал и запись
                    // на диск здесь ни при чём (база в памяти), а вот внешние
                    // ключи и размер кэша значимы: каскадные удаления держались
                    // на умолчании сборки SQLite.
                    memory_conn
                        .execute_batch("PRAGMA foreign_keys=ON;")
                        .context("Ошибка настройки foreign_keys (in-memory)")?;
                    memory_conn
                        .execute_batch("PRAGMA cache_size=-64000;")
                        .context("Ошибка настройки cache_size (in-memory)")?;
                    // Вся схема, как в `schema::initialize`, а не только миграции
                    // и индексы: файл мог создать `serve` и ещё не закончить. Без
                    // таблицы открытие падает, а без триггеров или таблиц FTS
                    // папка индексируется, но поиск по ней остаётся пустым.
                    register_sql_functions(&memory_conn)?;
                    schema::create_objects(&memory_conn)
                        .context("Ошибка создания схемы (in-memory)")?;
                    Ok(Self {
                        code_trigrams_enabled: code_trigrams::ready_for_writes(&memory_conn),
                        conn: memory_conn,
                        in_memory: true,
                        file_id: None,
                    })
                } else {
                    // Новая БД — чистая in-memory со схемой
                    Self::open_in_memory()
                }
            }
            memory::StorageMode::Disk => {
                eprintln!("[storage] Режим: disk (WAL)");
                Self::open_file(db_path)
            }
        }
    }

    /// Сохранить содержимое in-memory БД на диск.
    ///
    /// Используется после индексации в режиме InMemory, чтобы персистировать
    /// результаты. Безопасно вызывать и для disk-режима (создаст копию файла).
    pub fn flush_to_disk(&self, db_path: &Path) -> Result<()> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Не удалось создать директорию: {}", parent.display()))?;
        }
        // Connection::backup() открывает dst сам и не требует &mut dst
        self.conn
            .backup(
                rusqlite::MAIN_DB,
                db_path,
                None::<fn(rusqlite::backup::Progress)>,
            )
            .with_context(|| format!("Ошибка flush_to_disk: {}", db_path.display()))?;
        Ok(())
    }

    /// Принудительно выполнить checkpoint WAL с усечением файла до минимума.
    ///
    /// Используется в disk-режиме после bulk-операций (initial reindex, крупные
    /// batch'и watcher'а), где `PRAGMA wal_autocheckpoint=500` не успевает
    /// физически уменьшать WAL-файл — он только переносит страницы в основную БД,
    /// но сам файл WAL не truncate'ится.
    ///
    /// Возвращает (busy, log_pages, checkpointed_pages) — стандартный вывод
    /// SQLite `PRAGMA wal_checkpoint(TRUNCATE)`. В штатной работе интересен
    /// только busy=0 (успех); log_pages/checkpointed_pages — для диагностики.
    pub fn checkpoint_truncate(&self) -> Result<(i64, i64, i64)> {
        self.conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
                let busy: i64 = row.get(0)?;
                let log_pages: i64 = row.get(1)?;
                let checkpointed: i64 = row.get(2)?;
                Ok((busy, log_pages, checkpointed))
            })
            .context("PRAGMA wal_checkpoint(TRUNCATE) failed")
    }

    /// Схлопнуть журнал WAL, не дожидаясь освобождения базы читателями.
    ///
    /// Штатный `checkpoint_truncate` ждёт до `busy_timeout` соединения
    /// (умолчание rusqlite — 5 с), и это ожидание уходит в простой: сервер
    /// выдачи держит открытое чтение, а на рабочей машине каждая правка файла
    /// стоила 5,3 с. Данные читателям видны сразу после COMMIT, поэтому
    /// схлопывание — обслуживание, и ждать в нём нечего: переносим в базу всё,
    /// что можно прямо сейчас, и сразу возвращаемся.
    ///
    /// busy=1 в ответе означает, что перенос не завершён: журнал не схлопнут,
    /// потому что кто-то держит чтение. Это не ошибка, а признак — страницы
    /// останутся в WAL и уедут в базу при следующем схлопывании.
    ///
    /// Прежнее ожидание занятой базы возвращается на место ВСЕГДА, даже если
    /// схлопывание не удалось: иначе сбитая настройка осталась бы заниженной
    /// для всех последующих операций этого соединения.
    pub fn checkpoint_truncate_nowait(&self) -> Result<(i64, i64, i64)> {
        let saved: i64 = self
            .conn
            .query_row("PRAGMA busy_timeout;", [], |row| row.get(0))
            .context("PRAGMA busy_timeout failed")?;
        self.conn
            .busy_timeout(std::time::Duration::ZERO)
            .context("не удалось снять ожидание занятой базы")?;
        let outcome = self.checkpoint_truncate();
        let restored = self
            .conn
            .busy_timeout(std::time::Duration::from_millis(saved.max(0) as u64))
            .context("не удалось вернуть прежнее ожидание занятой базы");
        // Причину сбоя схлопывания не подменяем: ошибку возврата настройки
        // отдаём только тогда, когда само схлопывание прошло.
        outcome.and_then(|triple| restored.map(|()| triple))
    }

    // ── Files ────────────────────────────────────────────────────────────────

    /// Вставить или обновить запись файла; возвращает id строки
    pub fn upsert_file(&self, record: &FileRecord) -> Result<i64> {
        // `RETURNING id` — и вставка, и обновление, и чтение id одним запросом.
        // Раньше следом шёл отдельный `SELECT id FROM files WHERE path = ?`:
        // на 100 тыс. файлов это лишний проход по индексу на каждый.
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO files (path, content_hash, language, lines_total, indexed_at, mtime, file_size)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(path) DO UPDATE SET
                 content_hash = excluded.content_hash,
                 language     = excluded.language,
                 lines_total  = excluded.lines_total,
                 indexed_at   = excluded.indexed_at,
                 mtime        = COALESCE(excluded.mtime, files.mtime),
                 file_size    = COALESCE(excluded.file_size, files.file_size)
             RETURNING id",
        )?;
        let id: i64 = stmt
            .query_row(
                params![
                    record.path,
                    record.content_hash,
                    record.language,
                    record.lines_total as i64,
                    record.indexed_at,
                    record.mtime,
                    record.file_size,
                ],
                |row| row.get(0),
            )
            .context("upsert_file: ошибка выполнения запроса")?;
        Ok(id)
    }

    /// Получить только путь файла по id. Используется в post-filter
    /// (mcp/tools.rs) для применения path_glob к результатам search_*/get_*.
    pub fn get_path_by_file_id(&self, id: i64) -> Result<Option<String>> {
        let r: Option<String> = self
            .conn
            .query_row("SELECT path FROM files WHERE id = ?1", params![id], |row| {
                row.get(0)
            })
            .optional()
            .context("get_path_by_file_id")?;
        Ok(r)
    }

    /// Язык файла по id: отбор найденных определений по `language`.
    pub fn get_language_by_file_id(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT language FROM files WHERE id = ?1")?
            .query_row(params![id], |row| row.get(0))
            .optional()?)
    }

    /// Языки индекса, если `language` среди них нет. `None` — такой язык есть
    /// либо индекс пуст.
    pub fn languages_without(&self, language: &str) -> Result<Option<Vec<String>>> {
        let known = self
            .conn
            .prepare_cached("SELECT 1 FROM files WHERE language = ?1 LIMIT 1")?
            .exists([language])?;
        if known {
            return Ok(None);
        }
        let languages = self
            .conn
            .prepare_cached("SELECT DISTINCT language FROM files ORDER BY language")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((!languages.is_empty()).then_some(languages))
    }

    /// Индексный mtime файла (unix-секунды) по относительному пути из таблицы
    /// `files`. `None` если файла нет в индексе либо mtime не записан.
    ///
    /// Используется `mcp::tools::wrap_with_meta` для поля `_meta.file_mtimes` —
    /// write-triggered ленивая ревалидация в `mcp-cache-ci` сверяет этот mtime
    /// с observed-mtime из `mark-dirty` (см. карточку #1471).
    pub fn mtime_for_path(&self, path: &str) -> Option<i64> {
        let r: rusqlite::Result<Option<i64>> = self.conn.query_row(
            "SELECT mtime FROM files WHERE path = ?1",
            params![path],
            |row| row.get::<_, Option<i64>>(0),
        );
        // Нет строки → Err(QueryReturnedNoRows) → None; строка с NULL → Ok(None).
        r.ok().flatten()
    }

    /// Получить запись файла по пути
    pub fn get_file_by_path(&self, path: &str) -> Result<Option<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, path, content_hash, language, lines_total, indexed_at, mtime, file_size
             FROM files WHERE path = ?1",
        )?;
        let result = stmt.query_row(params![path], row_to_file);
        match result {
            Ok(r) => Ok(Some(r)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Получить все файлы в индексе
    pub fn get_all_files(&self) -> Result<Vec<FileRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, path, content_hash, language, lines_total, indexed_at, mtime, file_size
             FROM files ORDER BY path",
        )?;
        let rows = stmt.query_map([], row_to_file)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Обновить только mtime и file_size для существующего файла (без перепарсинга)
    pub fn update_file_metadata(&self, path: &str, mtime: i64, file_size: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE files SET mtime = ?1, file_size = ?2 WHERE path = ?3",
            params![mtime, file_size, path],
        )?;
        Ok(())
    }

    /// Удалить файл и все связанные записи (каскадно через FK).
    /// ВАЖНО: contentless-указатель `fts_text_files` НЕ обслуживается ни
    /// триггером, ни каскадом — поэтому ПЕРЕД каскадным удалением вручную
    /// снимаем токены текстового файла (для code-файлов это no-op).
    pub fn delete_file(&self, file_id: i64) -> Result<()> {
        self.delete_text_file_by_file(file_id)?;
        self.conn
            .execute("DELETE FROM files WHERE id = ?1", params![file_id])
            .context("delete_file: ошибка удаления")?;
        Ok(())
    }

    /// Удалить из индекса путь и всё поддерево под ним. Возвращает число
    /// удалённых записей.
    ///
    /// Нужно для исчезновения КАТАЛОГА: при переименовании папки ОС присылает
    /// одно событие на саму папку, а файлы внутри своих событий не получают.
    /// Точечное [`Self::delete_file`] по пути каталога не находит ничего (записи
    /// для каталога в `files` нет), и содержимое остаётся фантомом в выдаче до
    /// полной переиндексации.
    ///
    /// Префикс сравнивается через `substr`, а не `LIKE`: в путях встречаются
    /// `_` и `%`, а для `LIKE` это шаблонные символы — они дали бы лишние
    /// удаления (`my_dir/` совпал бы с `myXdir/`).
    pub fn delete_files_under_prefix(&self, rel_path: &str) -> Result<usize> {
        let prefix = format!("{}/", rel_path.trim_end_matches('/'));
        let ids: Vec<i64> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM files WHERE path = ?1 OR substr(path, 1, ?2) = ?3")?;
            let rows = stmt.query_map(
                params![rel_path, prefix.chars().count() as i64, prefix],
                |r| r.get(0),
            )?;
            rows.collect::<std::result::Result<Vec<i64>, _>>()?
        };
        for id in &ids {
            self.delete_file(*id)
                .context("delete_files_under_prefix: ошибка удаления файла поддерева")?;
        }
        Ok(ids.len())
    }

    // ── Functions ────────────────────────────────────────────────────────────

    /// Пакетная вставка функций
    pub fn insert_functions(&self, records: &[FunctionRecord]) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO functions
                 (file_id, name, qualified_name, line_start, line_end,
                  args, return_type, docstring, body, is_async, node_hash,
                  override_type, override_target)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
        )?;
        for r in records {
            stmt.execute(params![
                r.file_id,
                r.name,
                r.qualified_name,
                r.line_start as i64,
                r.line_end as i64,
                r.args,
                r.return_type,
                r.docstring,
                r.body,
                r.is_async as i32,
                r.node_hash,
                r.override_type,
                r.override_target,
            ])
            .context("insert_functions: ошибка вставки строки")?;
        }
        Ok(())
    }

    /// Удалить все функции файла
    pub fn delete_functions_by_file(&self, file_id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM functions WHERE file_id = ?1", params![file_id])
            .context("delete_functions_by_file")?;
        Ok(())
    }

    /// Записать признаки содержимого файла либо снять прежние. `fresh` — база
    /// пуста или прежние строки файла уже удалены пакетно.
    pub fn set_file_marks(&self, file_id: i64, marks: &FileMarks, fresh: bool) -> Result<()> {
        if marks.is_empty() {
            if !fresh {
                self.conn
                    .prepare_cached("DELETE FROM file_marks WHERE file_id = ?1")?
                    .execute([file_id])?;
            }
            return Ok(());
        }
        let derived = marks.derived.as_ref();
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO file_marks (file_id, lossy, derived_line, derived_phrase) \
                 VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![
                file_id,
                marks.lossy,
                derived.map(|d| d.header_line as i64),
                derived.map(|d| &d.phrase),
            ])?;
        Ok(())
    }

    // ── Признак неполного разбора (#138) ────────────────────────────────────

    /// Записать или снять признак неполного разбора файла. `None` снимает
    /// прежний признак: файл разобран полностью.
    pub fn set_file_parse_issue(
        &self,
        file_id: i64,
        issue: Option<&crate::parser::types::ParseIncomplete>,
    ) -> Result<()> {
        match issue {
            Some(issue) => {
                self.conn
                    .execute(
                        "INSERT OR REPLACE INTO file_parse_issues (file_id, reason, line, missing_json) \
                         VALUES (?1, ?2, ?3, ?4)",
                        params![
                            file_id,
                            issue.reason,
                            issue.line.map(|l| l as i64),
                            serde_json::to_string(&issue.missing)?
                        ],
                    )
                    .context("set_file_parse_issue")?;
            }
            None => {
                self.conn
                    .execute(
                        "DELETE FROM file_parse_issues WHERE file_id = ?1",
                        params![file_id],
                    )
                    .context("clear_file_parse_issue")?;
            }
        }
        Ok(())
    }

    /// Признаки неполного разбора по путям файлов. База прежней версии без
    /// таблицы и нечитаемая строка дают «признаков нет»: ответ инструмента от
    /// этого не ломается.
    pub fn file_parse_issues(
        &self,
        paths: Option<&[&str]>,
    ) -> Vec<(String, crate::parser::types::ParseIncomplete)> {
        let sql = "SELECT f.path, i.reason, i.line, i.missing_json \
                   FROM file_parse_issues i JOIN files f ON f.id = i.file_id \
                   ORDER BY f.path";
        let Ok(mut stmt) = self.conn.prepare_cached(sql) else {
            return Vec::new();
        };
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, String>(3)?,
            ))
        });
        let Ok(rows) = rows else {
            return Vec::new();
        };
        rows.filter_map(|row| row.ok())
            .filter(|(path, ..)| paths.is_none_or(|wanted| wanted.contains(&path.as_str())))
            .map(|(path, reason, line, missing)| {
                (
                    path,
                    crate::parser::types::ParseIncomplete {
                        reason,
                        line: line.and_then(|l| usize::try_from(l).ok()),
                        missing: serde_json::from_str(&missing).unwrap_or_default(),
                    },
                )
            })
            .collect()
    }

    // ── Classes ──────────────────────────────────────────────────────────────

    /// Пакетная вставка классов
    pub fn insert_classes(&self, records: &[ClassRecord]) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO classes
                 (file_id, name, line_start, line_end, bases, docstring, body, node_hash)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        )?;
        for r in records {
            stmt.execute(params![
                r.file_id,
                r.name,
                r.line_start as i64,
                r.line_end as i64,
                r.bases,
                r.docstring,
                r.body,
                r.node_hash,
            ])
            .context("insert_classes: ошибка вставки строки")?;
        }
        Ok(())
    }

    /// Удалить все классы файла
    pub fn delete_classes_by_file(&self, file_id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM classes WHERE file_id = ?1", params![file_id])
            .context("delete_classes_by_file")?;
        Ok(())
    }

    // ── Imports ──────────────────────────────────────────────────────────────

    /// Пакетная вставка импортов
    pub fn insert_imports(&self, records: &[ImportRecord]) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO imports (file_id, module, name, alias, line, kind)
             VALUES (?1,?2,?3,?4,?5,?6)",
        )?;
        for r in records {
            stmt.execute(params![
                r.file_id,
                r.module,
                r.name,
                r.alias,
                r.line as i64,
                r.kind,
            ])
            .context("insert_imports: ошибка вставки строки")?;
        }
        Ok(())
    }

    /// Удалить все импорты файла
    pub fn delete_imports_by_file(&self, file_id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM imports WHERE file_id = ?1", params![file_id])
            .context("delete_imports_by_file")?;
        Ok(())
    }

    // ── Calls ────────────────────────────────────────────────────────────────

    /// Пакетная вставка вызовов
    pub fn insert_calls(&self, records: &[CallRecord]) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO calls (file_id, caller, callee, line) VALUES (?1,?2,?3,?4)",
        )?;
        for r in records {
            stmt.execute(params![r.file_id, r.caller, r.callee, r.line as i64])
                .context("insert_calls: ошибка вставки строки")?;
        }
        Ok(())
    }

    /// Удалить все вызовы файла
    pub fn delete_calls_by_file(&self, file_id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM calls WHERE file_id = ?1", params![file_id])
            .context("delete_calls_by_file")?;
        Ok(())
    }

    // ── Variables ────────────────────────────────────────────────────────────

    /// Пакетная вставка переменных
    pub fn insert_variables(&self, records: &[VariableRecord]) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO variables (file_id, name, value, line) VALUES (?1,?2,?3,?4)",
        )?;
        for r in records {
            stmt.execute(params![r.file_id, r.name, r.value, r.line as i64])
                .context("insert_variables: ошибка вставки строки")?;
        }
        Ok(())
    }

    /// Удалить все переменные файла
    pub fn delete_variables_by_file(&self, file_id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM variables WHERE file_id = ?1", params![file_id])
            .context("delete_variables_by_file")?;
        Ok(())
    }

    // ── Text files ───────────────────────────────────────────────────────────

    /// FTS-очистка contentless-указателя для текстового файла: читает текущий
    /// сжатый текст из `text_contents`, разжимает и подаёт указателю команду
    /// удаления токенов (на contentless `delete` требует ИМЕННО старый текст).
    /// No-op, если записи нет / blob пустой. Нужно и при удалении, и перед
    /// повторной вставкой (идемпотентность contentless-указателя).
    fn fts_text_delete(&self, file_id: i64) -> Result<()> {
        let row: Option<Option<Vec<u8>>> = self
            .conn
            .prepare_cached("SELECT content_blob FROM text_contents WHERE file_id = ?1")?
            .query_row(params![file_id], |r| r.get::<_, Option<Vec<u8>>>(0))
            .optional()
            .context("fts_text_delete: SELECT text_contents")?;
        if let Some(Some(blob)) = row {
            // Сбой разжатия не должен ронять индексацию всей папки. Такое
            // возможно на записях, сделанных до появления единого правила
            // приёма: текстовый файл в сотни мегабайт не проходит защиту от
            // «архивной бомбы», и удаление его записи упиралось в эту ошибку —
            // папка целиком уходила в статус «ошибка». Цена продолжения —
            // осиротевшие слова в полнотекстовом указателе (в выдаче их
            // отсеивает соединение с `files`), и это несравнимо дешевле.
            let bytes = match Self::decode_zstd_safe(&blob) {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(
                        "снятие слов из полнотекстового поиска пропущено для file_id={}: {}",
                        file_id,
                        e
                    );
                    return Ok(());
                }
            };
            if let Ok(content) = String::from_utf8(bytes) {
                self.conn
                    .prepare_cached(
                        "INSERT INTO fts_text_files(fts_text_files, rowid, content) \
                         VALUES ('delete', ?1, ?2)",
                    )?
                    .execute(params![file_id, content])
                    .context("fts_text_delete: FTS delete")?;
            }
        }
        Ok(())
    }

    /// Вставить запись текстового файла: сырой текст СЖИМАЕТСЯ (zstd) в
    /// `text_contents`, плюс наполняется contentless-указатель `fts_text_files`
    /// (rowid = file_id). Идемпотентно: если запись уже была — старый токен
    /// указателя снимается, чтобы не задвоить.
    pub fn insert_text_file(&self, record: &TextFileRecord) -> Result<()> {
        self.insert_text_content(record.file_id, &record.content)
    }

    pub(crate) fn insert_text_content(&self, file_id: i64, content: &str) -> Result<()> {
        let blob = Self::compress_content(content).context("insert_text_file: zstd encode")?;
        self.insert_text_file_blob(file_id, &blob, content)
    }

    /// То же, что [`insert_text_file`], но принимает УЖЕ сжатый blob.
    /// Нужен на пути массовой индексации: сжатие вынесено в фазу параллельного
    /// парсинга, писатель только пишет. `fts_text` — сырой текст для FTS5
    /// (contentless-индексу нужен разжатый текст, blob для него не годится).
    pub fn insert_text_file_blob(&self, file_id: i64, blob: &[u8], fts_text: &str) -> Result<()> {
        // При отложенной сборке полнотекста (`defer_fts`) старые токены не
        // снимаем и новые не пишем: весь указатель будет пересобран из
        // `text_contents` в `build_fts_deferred`. Это убирает токенизацию
        // 52 тыс. текстовых файлов с критического пути записи.
        let deferred = self.fts_build_pending();
        if !deferred {
            // Снять старый FTS-токен, если запись существовала (повтор без delete).
            self.fts_text_delete(file_id)?;
        }
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO text_contents (file_id, content_blob, oversize) \
                 VALUES (?1, ?2, 0)",
            )?
            .execute(params![file_id, blob])
            .context("insert_text_file_blob: INSERT text_contents")?;
        if !deferred {
            self.conn
                .prepare_cached("INSERT INTO fts_text_files(rowid, content) VALUES (?1, ?2)")?
                .execute(params![file_id, fts_text])
                .context("insert_text_file_blob: FTS insert")?;
        }
        Ok(())
    }

    /// Удалить запись текстового файла: снимает токен contentless-указателя
    /// (по разжатому старому тексту) и удаляет строку `text_contents`.
    pub fn delete_text_file_by_file(&self, file_id: i64) -> Result<()> {
        if !self.fts_build_pending() {
            self.fts_text_delete(file_id)?;
        }
        self.conn
            .execute(
                "DELETE FROM text_contents WHERE file_id = ?1",
                params![file_id],
            )
            .context("delete_text_file_by_file")?;
        Ok(())
    }

    // ── file_contents (Phase 2): хранение content code-файлов с zstd-сжатием ──
    //
    // Для text-файлов content живёт в `text_files.content` (без сжатия — нужен
    // для FTS5). Для code-файлов (.py/.bsl/.rs/...) — в `file_contents.content_blob`
    // с zstd-сжатием. Файлы крупнее лимита получают `oversize=1`, `content_blob=NULL`.
    //
    // Различие "записи нет" vs "запись с oversize=1" важно:
    //   * нет записи → backfill ещё не дошёл (переходное состояние v0.7.x → 0.8.0)
    //   * запись с oversize=1 → файл намеренно пропущен из-за лимита

    /// zstd-уровень сжатия для file_contents. 3 — стандартный баланс
    /// скорости и коэффициента (~5× для текстового кода).
    pub const FILE_CONTENTS_ZSTD_LEVEL: i32 = 3;

    /// Максимальный размер разжатого buffer'а из `file_contents.content_blob`.
    /// Защита от zstd-bomb: вредоносный или повреждённый blob не сможет
    /// аллоцировать произвольно много RAM. 256 МБ — заведомо больше любого
    /// валидного code-файла (lim_max = 5 МБ default × 5× компрессия = 25 МБ;
    /// даже если оператор поднял `max_code_file_size_bytes` до 50 МБ,
    /// 256 МБ остаётся комфортным запасом).
    const FILE_CONTENTS_MAX_DECOMPRESSED_BYTES: usize = 256 * 1024 * 1024;

    /// Безопасный zstd-decode с лимитом на размер выходного буфера.
    /// Использует stream-decoder с `io::Read::take(limit)` — если разжатый
    /// размер превысит лимит, `read_to_end` остановится; затем мы сверяем
    /// фактический размер с лимитом и возвращаем ошибку, если совпало
    /// (значит decode был усечён — потенциальная zstd-bomb).
    fn decode_zstd_safe(blob: &[u8]) -> Result<Vec<u8>> {
        use std::io::Read;
        let mut decoder = zstd::stream::read::Decoder::new(blob)
            .context("decode_zstd_safe: открыть zstd-decoder")?;
        let mut out = Vec::new();
        let limit = Self::FILE_CONTENTS_MAX_DECOMPRESSED_BYTES as u64;
        // take(limit + 1) — читаем на 1 байт больше, чтобы отличить
        // «разжалось ровно в limit» (валидно) от «разжалось больше limit»
        // (zstd-bomb: данные ещё были, но мы остановились).
        let read = (&mut decoder)
            .take(limit + 1)
            .read_to_end(&mut out)
            .context("decode_zstd_safe: чтение разжатого потока")?;
        if read as u64 > limit {
            anyhow::bail!(
                "decode_zstd_safe: разжатый размер превысил лимит {} байт (zstd-bomb?)",
                Self::FILE_CONTENTS_MAX_DECOMPRESSED_BYTES
            );
        }
        Ok(out)
    }

    /// Сохранить content code-файла в `file_contents` с zstd-сжатием.
    /// Если `content.len() > max_size_bytes` — записывается «oversize»-запись
    /// с `content_blob=NULL`. Idempotent через `INSERT OR REPLACE`.
    pub fn upsert_file_content(
        &self,
        file_id: i64,
        content: &str,
        max_size_bytes: usize,
    ) -> Result<()> {
        if content.len() > max_size_bytes {
            return self.upsert_file_content_blob(file_id, None);
        }
        let blob = Self::compress_content(content).context("upsert_file_content: zstd encode")?;
        self.upsert_file_content_blob(file_id, Some(&blob))
    }

    /// Сжать content для хранения в `file_contents`/`text_contents`.
    /// Вынесено отдельной функцией, чтобы массовая индексация могла сжимать
    /// в фазе параллельного парсинга (rayon), а не в единственном потоке-писателе.
    pub fn compress_content(content: &str) -> Result<Vec<u8>> {
        // Именно bulk, а не encode_all: потоковый кодировщик не знает размер
        // источника и пишет в заголовок кадра уровневое окно распаковки 2 МБ.
        // Распаковщик заводит буфер окна такого размера НА КАЖДЫЙ файл, и при
        // разборе на всех ядрах рабочий набор перестаёт помещаться в кэш
        // процессора: полный перебор по содержимому почти не ускоряется от
        // числа ядер. С известным размером окно ужимается до размера файла.
        // Замер на 18.7 тыс. текстовых файлов (598 МБ после распаковки):
        // сжатых 57.1 МБ до и после, распаковка на 16 ядрах 596 → 121 мс.
        zstd::bulk::compress(content.as_bytes(), Self::FILE_CONTENTS_ZSTD_LEVEL)
            .context("compress_content: zstd encode")
    }

    /// Записать УЖЕ сжатый content. `None` — файл крупнее лимита: пишется
    /// oversize-запись без blob (тот же контракт, что у `upsert_file_content`).
    pub fn upsert_file_content_blob(&self, file_id: i64, blob: Option<&[u8]>) -> Result<()> {
        if !self.code_trigrams_enabled {
            return self.replace_file_content_blob(file_id, blob);
        }
        let transaction = self
            .conn
            .is_autocommit()
            .then(|| self.conn.unchecked_transaction())
            .transpose()?;
        self.replace_file_content_blob(file_id, blob)?;
        code_trigrams::store(&self.conn, file_id, blob)?;
        if let Some(transaction) = transaction {
            transaction.commit()?;
        }
        Ok(())
    }

    fn replace_file_content_blob(&self, file_id: i64, blob: Option<&[u8]>) -> Result<()> {
        match blob {
            Some(b) => self
                .conn
                .prepare_cached(
                    "INSERT OR REPLACE INTO file_contents (file_id, content_blob, oversize)
                     VALUES (?1, ?2, 0)",
                )?
                .execute(params![file_id, b])
                .context("upsert_file_content_blob: INSERT blob")?,
            None => self
                .conn
                .prepare_cached(
                    "INSERT OR REPLACE INTO file_contents (file_id, content_blob, oversize)
                     VALUES (?1, NULL, 1)",
                )?
                .execute(params![file_id])
                .context("upsert_file_content_blob: INSERT oversize")?,
        };
        Ok(())
    }

    pub(crate) fn configure_code_trigrams(
        &mut self,
        enabled: bool,
        stop: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<usize>> {
        let built = code_trigrams::configure(&mut self.conn, enabled, stop)?;
        self.code_trigrams_enabled = enabled && code_trigrams::ready_for_writes(&self.conn);
        Ok(built)
    }

    pub(crate) fn code_trigrams_enabled(&self) -> bool {
        self.code_trigrams_enabled
    }

    /// Получить только id файла по пути. Лёгкая альтернатива `get_file_by_path`,
    /// когда нужен только PK (например, в backfill `file_contents`).
    pub fn get_file_id_by_path(&self, path: &str) -> Result<Option<i64>> {
        self.conn
            .prepare_cached("SELECT id FROM files WHERE path = ?1")
            .and_then(|mut st| st.query_row([path], |r| r.get(0)).optional())
            .context("get_file_id_by_path")
    }

    /// Список code-файлов, у которых нет записи в `file_contents` И нет записи
    /// в `text_files` (т.е. это code-файлы, которым нужен backfill после
    /// миграции v0.7.x → v0.8.0). Возвращает `(file_id, path)`-пары, отсортированные
    /// по пути. Используется отдельной фазой backfill в `full_reindex` —
    /// независимо от того, изменился ли mtime файла.
    pub fn list_code_files_without_content(&self) -> Result<Vec<(i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT fi.id, fi.path
             FROM files fi
             WHERE fi.id NOT IN (SELECT file_id FROM file_contents)
               AND fi.id NOT IN (SELECT file_id FROM text_contents)
             ORDER BY fi.path",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Есть ли запись в `text_files` для file_id. Используется backfill'ом
    /// `file_contents`, чтобы пропускать text-файлы (их content уже в text_files).
    pub fn has_text_file(&self, file_id: i64) -> Result<bool> {
        let n: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM text_contents WHERE file_id = ?1",
                params![file_id],
                |r| r.get(0),
            )
            .context("has_text_file")?;
        Ok(n > 0)
    }

    /// Удалить запись `file_contents` (на случай удаления файла без CASCADE).
    /// При штатной работе срабатывает `ON DELETE CASCADE` — этот метод нужен
    /// только для явного контроля.
    pub fn delete_file_content(&self, file_id: i64) -> Result<()> {
        self.conn
            .execute(
                "DELETE FROM file_contents WHERE file_id = ?1",
                params![file_id],
            )
            .context("delete_file_content")?;
        Ok(())
    }

    /// Есть ли запись в `file_contents` для file_id (любого вида — содержательная
    /// или oversize). Используется backfill'ом, чтобы пропускать уже обработанные.
    pub fn has_file_content(&self, file_id: i64) -> Result<bool> {
        let n: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM file_contents WHERE file_id = ?1",
                params![file_id],
                |r| r.get(0),
            )
            .context("has_file_content")?;
        Ok(n > 0)
    }

    /// Прочитать content code-файла и oversize-флаг.
    /// Возвращает:
    ///   * `None` — записи нет (backfill ещё не дошёл, переходное состояние).
    ///   * `Some((Some(content), false))` — нормальная запись, content разжат из zstd.
    ///   * `Some((None, true))` — файл oversize, content намеренно не сохранён.
    pub fn read_file_content(&self, file_id: i64) -> Result<Option<(Option<String>, bool)>> {
        let row: Option<(Option<Vec<u8>>, i64)> = self
            .conn
            .query_row(
                "SELECT content_blob, oversize FROM file_contents WHERE file_id = ?1",
                params![file_id],
                |r| Ok((r.get::<_, Option<Vec<u8>>>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()
            .context("read_file_content: SELECT")?;
        let Some((blob_opt, oversize_int)) = row else {
            return Ok(None);
        };
        let oversize = oversize_int != 0;
        let content_opt = match blob_opt {
            None => None, // oversize-запись или повреждённая (oversize=0, blob=NULL — не должно случаться)
            Some(blob) => {
                let bytes =
                    Self::decode_zstd_safe(&blob).context("read_file_content: zstd decode")?;
                let text =
                    text_without_bom(bytes).context("read_file_content: UTF-8 из zstd-blob")?;
                Some(text)
            }
        };
        Ok(Some((content_opt, oversize)))
    }

    /// Прочитать текст text-файла из `text_contents` (разжать zstd, без BOM).
    /// `None` — записи нет / blob пустой. Зеркало `read_file_content` для
    /// текстовой стороны, но без oversize-семантики (text хранится целиком).
    pub fn read_text_content(&self, file_id: i64) -> Result<Option<String>> {
        let blob: Option<Option<Vec<u8>>> = self
            .conn
            .query_row(
                "SELECT content_blob FROM text_contents WHERE file_id = ?1",
                params![file_id],
                |r| r.get::<_, Option<Vec<u8>>>(0),
            )
            .optional()
            .context("read_text_content: SELECT text_contents")?;
        match blob {
            None | Some(None) => Ok(None),
            Some(Some(b)) => {
                let bytes = Self::decode_zstd_safe(&b).context("read_text_content: zstd decode")?;
                let text = text_without_bom(bytes).context("read_text_content: UTF-8")?;
                Ok(Some(text))
            }
        }
    }

    /// grep_code: regex-поиск по содержимому **code-файлов** через `file_contents`.
    /// Содержимое хранится сжатым zstd, поэтому SQL делает только pre-filter
    /// по path_glob/language; сам regex применяется к разжатому тексту в Rust.
    /// Файлы oversize=1 (без content) пропускаются.
    ///
    /// Параметры идентичны `grep_text_filtered` для совместимости в MCP-слое.
    pub fn grep_code_filtered(
        &self,
        regex_pattern: &str,
        path_glob: Option<&str>,
        language: Option<&str>,
        limit: usize,
        context_lines: usize,
        max_total_bytes: usize,
    ) -> Result<(Vec<GrepTextMatch>, bool, usize)> {
        self.grep_code_filtered_budgeted(
            regex_pattern,
            path_glob,
            language,
            limit,
            context_lines,
            max_total_bytes,
            crate::storage::search_support::SearchBudget::UNLIMITED,
            0,
        )
        .map(|(matches, truncated, unreadable, _)| (matches, truncated, unreadable))
    }

    /// Общий каркас grep по сжатому содержимому С БЮДЖЕТОМ прохода (#31).
    ///
    /// Общая реализация основных и дополнительных проходов. Порции проходят
    /// параллельный regex-отсев после резервирования и ограниченной распаковки.
    /// Слияние идёт в порядке путей; наружу передаётся фактический расход.
    #[allow(clippy::too_many_arguments)]
    fn grep_zstd_budgeted(
        &self,
        from: &str,
        alias: &str,
        base_conds: &[&str],
        regex_pattern: &str,
        path_glob: Option<&str>,
        language: Option<&str>,
        limit: usize,
        context_lines: usize,
        max_total_bytes: usize,
        budget: crate::storage::search_support::SearchBudget,
        skip: usize,
    ) -> Result<(
        Vec<GrepTextMatch>,
        bool,
        usize,
        crate::storage::search_support::SearchUsage,
    )> {
        let compiled = regex::RegexBuilder::new(regex_pattern)
            .multi_line(true)
            .build()
            .context("grep: невалидный regex")?;

        let in_place = matches_lines_in_place(regex_pattern);

        let mut conds: Vec<String> = base_conds.iter().map(|c| (*c).to_string()).collect();
        let mut params_dyn: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(g) = path_glob {
            let variants = expand_glob_variants(g);
            conds.push(format!(
                "({})",
                vec!["unicode_nfc(fi.path) GLOB ?"; variants.len()].join(" OR ")
            ));
            for v in variants {
                params_dyn.push(Box::new(normalize_glob(&v)));
            }
        }
        if let Some(l) = language {
            conds.push("fi.language = ?".to_string());
            params_dyn.push(Box::new(l.to_string()));
        }
        use crate::storage::search_support::{
            deadline_expired, record_usage, remaining_budget, SearchBudget, SearchStop, SearchUsage,
        };
        let budget = remaining_budget(budget);
        // Keep finite budgets and scoped requests on the original ordered scan.
        // The FTS lookup and file reads must stay in the same SQLite snapshot.
        let candidates = if alias == "fc"
            && path_glob.is_none()
            && language.is_none()
            && budget == SearchBudget::UNLIMITED
        {
            match code_trigrams::candidates(&self.conn, regex_pattern) {
                Ok(candidates) => candidates,
                Err(error) => {
                    tracing::debug!(%error, "grep_code trigram lookup failed; scanning files");
                    None
                }
            }
        } else {
            None
        };
        if let Some(candidates) = &candidates {
            conds.push("fc.file_id IN (SELECT value FROM json_each(?))".to_string());
            params_dyn.push(Box::new(serde_json::to_string(&candidates.ids)?));
        }
        let limit = limit.max(1).min(budget.max_matches);
        let sql = format!(
            "SELECT fi.path, {alias}.content_blob, {alias}.oversize
             FROM {from}
             JOIN files fi ON fi.id = {alias}.file_id
             WHERE {}
             ORDER BY fi.path",
            conds.join(" AND ")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let params_refs: Vec<&dyn rusqlite::ToSql> = params_dyn
            .iter()
            .map(|b| &**b as &dyn rusqlite::ToSql)
            .collect();
        let mut rows = stmt.query(params_refs.as_slice())?;
        use rayon::prelude::*;
        let max_decoded = Self::FILE_CONTENTS_MAX_DECOMPRESSED_BYTES.saturating_add(1);
        let mut results = Vec::new();
        let mut total_bytes = 0usize;
        let mut to_skip = skip;
        let mut usage = SearchUsage::new();
        usage.trigram_prefilter = candidates.is_some();
        let mut chunk_cap = 64usize;
        let mut exhausted = false;
        // Строки выборки читаются по порядку, а распаковка, проверка UTF-8 и
        // regex-отсев идут параллельно по заранее прочитанной порции: в один
        // поток распаковка всей выгрузки занимала большую часть времени
        // полного прохода. Учёт бюджета ниже повторяет последовательный проход
        // строка за строкой, поэтому выдача, причина остановки и расход те же.
        // Ошибка перехода к строке хранится в очереди, ошибки чтения полей - в
        // самой строке, и каждая возвращается на том шаге учёта, где её поднимал
        // последовательный проход: до строк после точки остановки он не доходил.
        let mut prefetched: std::collections::VecDeque<Result<PrefetchedFile>> =
            std::collections::VecDeque::new();
        let mut rows_done = false;
        let mut next_file = |prefetched: &mut std::collections::VecDeque<
            Result<PrefetchedFile>,
        >|
         -> Result<Option<PrefetchedFile>> {
            if prefetched.is_empty() && !rows_done {
                let mut raw: Vec<Result<PrefetchRow>> = Vec::new();
                let mut raw_bytes = 0usize;
                let mut raw_decoded = 0usize;
                while raw.len() < PREFETCH_ROWS
                    && raw_bytes < PREFETCH_COMPRESSED_BYTES
                    && raw_decoded < PREFETCH_DECODED_BYTES
                {
                    if !raw.is_empty() && deadline_expired() {
                        break;
                    }
                    let row = match rows.next() {
                        Ok(Some(row)) => row,
                        Ok(None) => {
                            rows_done = true;
                            break;
                        }
                        Err(e) => {
                            raw.push(Err(e.into()));
                            rows_done = true;
                            break;
                        }
                    };
                    let item = PrefetchRow::read(row);
                    if let Some(blob) = &item.blob {
                        raw_bytes += blob.len();
                        if !item.oversize {
                            raw_decoded += frame_decoded_len(blob, max_decoded);
                        }
                    }
                    raw.push(Ok(item));
                }
                prefetched.extend(
                    raw.into_par_iter()
                        .map(|item| {
                            item.map(|row| PrefetchedFile::decode(row, max_decoded, &compiled))
                        })
                        .collect::<Vec<_>>(),
                );
            }
            prefetched.pop_front().transpose()
        };
        let scan = (|| -> Result<()> {
            while !exhausted && usage.stopped.is_none() {
                let mut chunk: Vec<(String, String, bool)> = Vec::new();
                let mut chunk_bytes = 0usize;
                let mut pending_stop = None;
                // Расход и резерв распаковки определяются до слияния порции.
                // Размер шапки zstd не предполагается известным: расход файла
                // ограничен фактическим остатком, как у декодера с `take`.
                while chunk.len() < chunk_cap && chunk_bytes < 8 * 1024 * 1024 {
                    if deadline_expired() {
                        pending_stop = Some(SearchStop::Cancelled);
                        break;
                    }
                    let Some(mut file) = next_file(&mut prefetched)? else {
                        exhausted = true;
                        break;
                    };
                    if usage.files >= budget.max_files {
                        pending_stop = Some(SearchStop::Files);
                        break;
                    }
                    if results.len() >= limit {
                        pending_stop = Some(SearchStop::Matches);
                        break;
                    }
                    if let Some(e) = file.errors.path.take() {
                        return Err(e);
                    }
                    if !usage.trigram_prefilter {
                        usage.dependent_files.push(file.path.clone());
                    }
                    if let Some(e) = file.errors.blob.take() {
                        return Err(e);
                    }
                    if file.compressed
                        > budget
                            .max_compressed_bytes
                            .saturating_sub(usage.compressed_bytes)
                    {
                        pending_stop = Some(SearchStop::CompressedBytes);
                        break;
                    }
                    let remaining = budget
                        .max_uncompressed_bytes
                        .saturating_sub(usage.uncompressed_bytes);
                    if remaining == 0 {
                        pending_stop = Some(SearchStop::UncompressedBytes);
                        break;
                    }
                    usage.files += 1;
                    usage.compressed_bytes += file.compressed;
                    if let Some(e) = file.errors.oversize.take() {
                        return Err(e);
                    }
                    let (decoded_len, content, has_match, failed_blob) = match file.body {
                        PrefetchedBody::Oversize => {
                            usage.oversize += 1;
                            continue;
                        }
                        PrefetchedBody::Missing => {
                            usage.unreadable += 1;
                            continue;
                        }
                        PrefetchedBody::Decoded {
                            decoded_len,
                            content,
                            has_match,
                            failed_blob,
                        } => (decoded_len, content, has_match, failed_blob),
                    };
                    // Сколько байт отдаст повреждённый кадр до ошибки, зависит
                    // от предела чтения, поэтому при остатке меньше потолка он
                    // распаковывается заново с тем же пределом, что раньше.
                    let charged = match failed_blob {
                        Some(blob) if remaining < max_decoded => {
                            decoded_prefix_len(&blob, remaining)
                        }
                        _ => decoded_len.min(remaining.min(max_decoded)),
                    };
                    usage.uncompressed_bytes += charged;
                    if charged >= remaining {
                        pending_stop = Some(SearchStop::UncompressedBytes);
                        break;
                    }

                    let Some((raw_len, content)) = content else {
                        usage.unreadable += 1;
                        continue;
                    };
                    chunk_bytes += raw_len;
                    chunk.push((file.path, content, has_match));
                }
                'merge: for (path, content, has_match) in chunk.iter() {
                    let has_match = *has_match;
                    if deadline_expired() {
                        usage.stopped = Some(SearchStop::Cancelled);
                        break;
                    }
                    if !has_match {
                        continue;
                    }
                    // Все строки нужны только соседям совпадения.
                    let lines: Vec<&str> = if context_lines == 0 {
                        Vec::new()
                    } else {
                        content.lines().collect()
                    };
                    for (i, line) in MatchingLines::new(content, &compiled, in_place) {
                        // Прежние страницы: совпадение не отдаётся и предел не тратит.
                        if to_skip > 0 {
                            to_skip -= 1;
                            continue;
                        }
                        let context: Vec<ContextLine> = if context_lines == 0 {
                            Vec::new()
                        } else {
                            (i.saturating_sub(context_lines)
                                ..i.saturating_add(context_lines)
                                    .saturating_add(1)
                                    .min(lines.len()))
                                .map(|j| ContextLine {
                                    line: j + 1,
                                    content: lines[j].to_string(),
                                })
                                .collect()
                        };
                        let bytes = path.len()
                            + line.len()
                            + context.iter().map(|c| c.content.len()).sum::<usize>();
                        if bytes > max_total_bytes.saturating_sub(total_bytes) {
                            usage.stopped = Some(SearchStop::ResponseBytes);
                            break 'merge;
                        }
                        total_bytes += bytes;
                        results.push(GrepTextMatch {
                            path: path.clone(),
                            line: i + 1,
                            content: line.to_string(),
                            context,
                        });
                        usage.matches += 1;
                        if results.len() >= limit {
                            usage.stopped = Some(SearchStop::Matches);
                            break 'merge;
                        }
                    }
                }
                if usage.stopped.is_none() {
                    usage.stopped = pending_stop;
                }
                chunk_cap = (chunk_cap * 2).min(4096);
            }
            Ok(())
        })();
        record_usage(&usage);
        scan?;
        Ok((results, usage.stopped.is_some(), usage.unreadable, usage))
    }

    /// Ограниченный вариант [`Self::grep_code_filtered`] (#31): тот же отбор,
    /// но с бюджетом прохода и сведениями о причинах остановки.
    #[allow(clippy::too_many_arguments)]
    pub fn grep_code_filtered_budgeted(
        &self,
        regex_pattern: &str,
        path_glob: Option<&str>,
        language: Option<&str>,
        limit: usize,
        context_lines: usize,
        max_total_bytes: usize,
        budget: crate::storage::search_support::SearchBudget,
        skip: usize,
    ) -> Result<(
        Vec<GrepTextMatch>,
        bool,
        usize,
        crate::storage::search_support::SearchUsage,
    )> {
        self.grep_zstd_budgeted(
            "file_contents fc",
            "fc",
            &["1 = 1"],
            regex_pattern,
            path_glob,
            language,
            limit,
            context_lines,
            max_total_bytes,
            budget,
            skip,
        )
    }

    /// Ограниченный вариант [`Self::grep_text_filtered`] (#31).
    #[allow(clippy::too_many_arguments)]
    pub fn grep_text_filtered_budgeted(
        &self,
        regex_pattern: &str,
        path_glob: Option<&str>,
        language: Option<&str>,
        limit: usize,
        context_lines: usize,
        max_total_bytes: usize,
        budget: crate::storage::search_support::SearchBudget,
        skip: usize,
    ) -> Result<(
        Vec<GrepTextMatch>,
        bool,
        usize,
        crate::storage::search_support::SearchUsage,
    )> {
        self.grep_zstd_budgeted(
            "text_contents tc",
            "tc",
            &["1 = 1"],
            regex_pattern,
            path_glob,
            language,
            limit,
            context_lines,
            max_total_bytes,
            budget,
            skip,
        )
    }

    /// Сколько файлов в области поиска пропущено по размеру (`oversize`):
    /// у них нет content в `file_contents`, поэтому `grep_code` их не видит.
    /// Нужно, чтобы пустая выдача называла ЧИСЛО, а не общую оговорку
    /// «oversize-файлы пропускаются» (issue #23).
    pub fn count_oversize_files(&self, language: Option<&str>) -> i64 {
        let sql_with_lang = "SELECT COUNT(*)
             FROM file_contents fc
             JOIN files fi ON fi.id = fc.file_id
             WHERE fc.oversize = 1 AND fi.language = ?1";
        let sql_all = "SELECT COUNT(*) FROM file_contents WHERE oversize = 1";
        let result = match language {
            Some(lang) => self
                .conn
                .query_row(sql_with_lang, params![lang], |r| r.get(0)),
            None => self.conn.query_row(sql_all, [], |r| r.get(0)),
        };
        result.unwrap_or(0)
    }

    // ── Поисковые запросы ────────────────────────────────────────────────────

    /// Полнотекстовый поиск функций через FTS5.
    ///
    /// Запрос строится через [`build_fts_or_query`]: многословный запрос
    /// (описание «расчёт цены продажи», а не точное имя) превращается в
    /// `"слово"* OR "слово"* …` — совпадение по ЛЮБОМУ слову, префиксные термы.
    /// Ранжирование — `bm25` с весами столбцов: имя важнее qualified_name,
    /// тех важнее docstring, тех важнее тела. Функции, где слова лишь в
    /// теле/комментариях, идут ниже, но не теряются (раньше неявный AND давал
    /// пусто). Запрос из одного имени ставит функции с этим именем
    /// ([`ExactName`]) впереди: по `bm25` их обгоняют функции с более
    /// длинным именем того же начала (префиксный терм) и функции, которые часто
    /// зовут искомую в теле, и без этого правила определение выпадает из `limit`.
    pub fn search_functions(
        &self,
        query: &str,
        limit: usize,
        language: Option<&str>,
    ) -> Result<Vec<FunctionRecord>> {
        self.search_functions_page(query, limit, 0, language)
    }

    /// Выдача [`search_functions`](Self::search_functions) со смещения `offset`.
    pub(crate) fn search_functions_page(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
        language: Option<&str>,
    ) -> Result<Vec<FunctionRecord>> {
        self.search_functions_ordered(query, limit, offset, language, true)
    }

    /// Выдача [`search_functions`](Self::search_functions) в чистом порядке
    /// `bm25` — предвыборка для сужения по пути: точные совпадения вне пути не
    /// должны вытеснять из неё остальные. Без фильтра языка ранжирует один
    /// полнотекстовый индекс ([`fts_ranked_ids`](Self::fts_ranked_ids)).
    #[cfg(test)]
    pub(crate) fn search_functions_by_rank(
        &self,
        query: &str,
        limit: usize,
        language: Option<&str>,
    ) -> Result<Vec<FunctionRecord>> {
        if language.is_none() {
            let ids = self.fts_ranked_ids("fts_functions", "10.0, 5.0, 2.0, 1.0", query, limit)?;
            let one = format!(
                "SELECT {} FROM functions f WHERE f.id = ?1",
                function_columns("f.")
            );
            if let Some(rows) = self.load_in_order(&one, &ids, row_to_function)? {
                return Ok(rows);
            }
        }
        self.search_functions_ordered(query, limit, 0, language, false)
    }

    /// `rowid` первых `limit` строк полнотекстового индекса `fts` по `bm25` с
    /// весами столбцов `weights` — порядок и веса те же, что у запроса с
    /// соединением, но таблица при ранжировании не читается. У популярного слова
    /// кандидатов тысячи, и поиск строки таблицы ради каждого из них — основная
    /// цена такого запроса; полные записи дочитываются только для попавших в
    /// предел ([`load_in_order`](Self::load_in_order)).
    #[cfg(test)]
    fn fts_ranked_ids(
        &self,
        fts: &str,
        weights: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT rowid FROM {fts} WHERE {fts} MATCH ?1 ORDER BY bm25({fts}, {weights}), rowid LIMIT ?2"
        ))?;
        let ids = stmt
            .query_map(params![build_fts_or_query(query), sql_int(limit)], |r| {
                r.get(0)
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// Записи по `id` в их порядке (`sql` выбирает одну запись по `?1`). `None`,
    /// если какой-то записи нет: индекс отстал от таблицы (при пакетном
    /// обновлении он перестраивается в конце), и вызывающий берёт запрос с
    /// соединением, который такие строки отбрасывает.
    #[cfg(test)]
    fn load_in_order<T>(
        &self,
        sql: &str,
        ids: &[i64],
        row: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<Vec<T>>> {
        let mut one = self.conn.prepare(sql)?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            match one.query_row(params![id], &row).optional()? {
                Some(record) => out.push(record),
                None => return Ok(None),
            }
        }
        Ok(Some(out))
    }

    /// `id` строк с точным именем `exact` в файлах под образцом `glob`, чей путь
    /// пропускает `keep`, по возрастанию — не больше `want`.
    ///
    /// Кандидаты — слова запроса по столбцу имени (`sql.candidates`), их
    /// `rowid` полнотекстовый индекс отдаёт без чтения таблицы. Если образец
    /// ограничивает файлы буквальным началом пути и файлов под ним не больше, чем
    /// кандидатов ([`files_under_glob`](Self::files_under_glob)), строка таблицы
    /// читается (`sql.by_id`: язык и точное имя) только у кандидатов среди
    /// функций этих файлов (`sql.in_scope`, по индексам пути и `file_id`): полный
    /// путь, каталог без файлов или без функций не читают тысячи строк
    /// популярного имени вне пути. Иначе кандидаты с точным именем идут одним
    /// запросом (`sql.by_name`) по возрастанию `id`, путь проверяется у каждого, и
    /// обход останавливается, набрав `want`.
    ///
    /// Запросы не сортируют в SQLite: у популярного имени тысячи строк, и
    /// сортировка под кешем соединения пула уходит во временный файл, который на
    /// базе только для чтения может не открыться. `bm25` не считается: у строк с
    /// точным именем столбец имени одинаковый, и счёт у них равный.
    #[allow(clippy::too_many_arguments)]
    fn exact_name_ids(
        &self,
        sql: &NamedSql,
        query: &str,
        language: Option<&str>,
        exact: &ExactName,
        want: usize,
        glob: &str,
        keep: &dyn Fn(&str) -> bool,
    ) -> Result<Vec<i64>> {
        let words = format!("name : ({})", build_fts_or_query(query));
        let candidates: Vec<i64> = self
            .conn
            .prepare_cached(sql.candidates)?
            .query_map(params![words], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut ids = Vec::new();
        if let Some(files) = self.files_under_glob(glob, candidates.len(), keep)? {
            let files: std::collections::HashSet<i64> = files.into_iter().collect();
            let mut in_scope = std::collections::HashSet::new();
            let mut stmt = self.conn.prepare_cached(sql.in_scope)?;
            for prefix in glob_prefixes(glob).unwrap_or_default() {
                let rows = stmt.query_map(params![format!("{prefix}*")], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })?;
                for row in rows {
                    let (file_id, id) = row?;
                    if files.contains(&file_id) {
                        in_scope.insert(id);
                    }
                }
            }
            let mut by_id = self.conn.prepare_cached(sql.by_id)?;
            for id in candidates.into_iter().filter(|id| in_scope.contains(id)) {
                if ids.len() == want {
                    break;
                }
                let found = by_id
                    .query_row(
                        params![id, language, exact.key, exact.min_len, exact.max_len],
                        |_| Ok(()),
                    )
                    .optional()?;
                if found.is_some() {
                    ids.push(id);
                }
            }
            return Ok(ids);
        }
        let mut stmt = self.conn.prepare_cached(sql.by_name)?;
        let mut rows = stmt.query(params![
            words,
            language,
            exact.key,
            exact.min_len,
            exact.max_len
        ])?;
        while ids.len() < want {
            let Some(row) = rows.next()? else { break };
            if keep(row.get_ref(1)?.as_str()?) {
                ids.push(row.get::<_, i64>(0)?);
            }
        }
        Ok(ids)
    }

    /// Файлы под образцом пути `glob`, которые пропускает `keep`, по
    /// возрастанию `id` — если у каждого варианта образца есть буквальное начало
    /// ([`glob_prefixes`]) и файлов с таким началом не больше `cap`. Начало ищется
    /// по индексу пути, и полный путь или каталог, которого нет, обходятся за один
    /// поиск по индексу. Иначе `None`: образец без буквального начала
    /// (`**/Module.bsl`) или файлов под ним больше `cap`.
    pub(crate) fn files_under_glob(
        &self,
        glob: &str,
        cap: usize,
        keep: &dyn Fn(&str) -> bool,
    ) -> Result<Option<Vec<i64>>> {
        let Some(prefixes) = glob_prefixes(glob) else {
            return Ok(None);
        };
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id, path FROM files WHERE path GLOB ?1 LIMIT ?2")?;
        let mut ids = Vec::new();
        let mut seen = 0;
        for prefix in prefixes {
            let mut rows = stmt.query(params![format!("{prefix}*"), cap as i64 + 1])?;
            while let Some(row) = rows.next()? {
                seen += 1;
                if seen > cap {
                    return Ok(None);
                }
                if keep(row.get_ref(1)?.as_str()?) {
                    ids.push(row.get::<_, i64>(0)?);
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(Some(ids))
    }

    /// Функции с точным именем запроса ([`ExactName`]) в файлах под образцом
    /// `glob`, чей путь пропускает `keep`, — не больше `want`; без точного имени —
    /// пусто. Тела и описания не читаются, и определения под путём находятся,
    /// сколько бы их ни было вне его. Кандидаты — слова запроса по столбцу имени с
    /// префиксом, как у основного запроса: фраза целиком не находит имя,
    /// записанное в разложенной форме (NFD).
    pub(crate) fn search_functions_named(
        &self,
        query: &str,
        language: Option<&str>,
        want: usize,
        glob: &str,
        keep: &dyn Fn(&str) -> bool,
    ) -> Result<Vec<FunctionRecord>> {
        let Some(exact) = ExactName::of(query) else {
            return Ok(Vec::new());
        };
        let ids = self.exact_name_ids(
            &FUNCTIONS_NAMED_SQL,
            query,
            language,
            &exact,
            want,
            glob,
            keep,
        )?;
        let mut one = self.conn.prepare(&format!(
            "SELECT {} FROM functions f WHERE f.id = ?1",
            function_columns("f.")
        ))?;
        ids.into_iter()
            .map(|id| {
                one.query_row(params![id], row_to_function)
                    .map_err(Into::into)
            })
            .collect()
    }

    fn search_functions_ordered(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
        language: Option<&str>,
        exact_first: bool,
    ) -> Result<Vec<FunctionRecord>> {
        let safe_query = build_fts_or_query(query);
        let exact = exact_first.then(|| ExactName::of(query)).flatten();
        let (key, min_len, max_len) = exact_name_params(exact.as_ref());
        match language {
            Some(lang) => {
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT {}
                     FROM fts_functions ft
                     JOIN functions f ON f.id = ft.rowid
                     JOIN files fi ON fi.id = f.file_id
                     WHERE fts_functions MATCH ?1 AND fi.language = ?2
                     ORDER BY CASE WHEN length(f.name) BETWEEN ?5 AND ?6
                                   THEN lower(unicode_nfc(f.name)) = ?4 ELSE 0 END DESC,
                              bm25(fts_functions, 10.0, 5.0, 2.0, 1.0), f.id
                     LIMIT ?3 OFFSET ?7",
                    function_columns("f.")
                ))?;
                let rows = stmt.query_map(
                    params![
                        safe_query,
                        lang,
                        sql_int(limit),
                        key,
                        min_len,
                        max_len,
                        sql_int(offset)
                    ],
                    row_to_function,
                )?;
                rows.map(|r| r.map_err(Into::into)).collect()
            }
            None => {
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT {}
                     FROM fts_functions ft
                     JOIN functions f ON f.id = ft.rowid
                     WHERE fts_functions MATCH ?1
                     ORDER BY CASE WHEN length(f.name) BETWEEN ?4 AND ?5
                                   THEN lower(unicode_nfc(f.name)) = ?3 ELSE 0 END DESC,
                              bm25(fts_functions, 10.0, 5.0, 2.0, 1.0), f.id
                     LIMIT ?2 OFFSET ?6",
                    function_columns("f.")
                ))?;
                let rows = stmt.query_map(
                    params![
                        safe_query,
                        sql_int(limit),
                        key,
                        min_len,
                        max_len,
                        sql_int(offset)
                    ],
                    row_to_function,
                )?;
                rows.map(|r| r.map_err(Into::into)).collect()
            }
        }
    }

    /// Полнотекстовый поиск классов через FTS5. См. [`search_functions`] —
    /// та же OR-семантика, bm25-ранжирование (столбцы: имя, docstring, тело) и
    /// точное имя впереди.
    pub fn search_classes(
        &self,
        query: &str,
        limit: usize,
        language: Option<&str>,
    ) -> Result<Vec<ClassRecord>> {
        self.search_classes_page(query, limit, 0, language)
    }

    /// Выдача [`search_classes`](Self::search_classes) со смещения `offset`.
    pub(crate) fn search_classes_page(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
        language: Option<&str>,
    ) -> Result<Vec<ClassRecord>> {
        self.search_classes_ordered(query, limit, offset, language, true)
    }

    /// `id` записей по `bm25` в файлах, чей путь пропускает `keep`, кроме `seen`, —
    /// не больше `want`; второе — просмотрено записей, третье — просмотрены ли все.
    ///
    /// Совпадения ранжируются одним проходом, тела не читаются. Путь узнаётся по
    /// порядку, пока страница не набрана. Не набралась за [`RANKED_CHECKS`] — путь,
    /// видимо, редкий: дальше отбор идёт по записям файлов под ним, если этих файлов
    /// меньше, чем оставшихся совпадений. Иначе проверка по одной ограничена
    /// [`RANKED_SCAN_CAP`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ranked_ids_in_path(
        &self,
        kind: RankedKind,
        query: &str,
        glob: &str,
        want: usize,
        language: Option<&str>,
        seen: &std::collections::HashSet<i64>,
        keep: &dyn Fn(&str) -> bool,
    ) -> Result<(Vec<i64>, usize, bool)> {
        let (fts, weights, table) = kind.parts();
        let mut ranked = self
            .conn
            .prepare_cached(&format!(
                "SELECT bm25({fts}, {weights}), rowid FROM {fts} WHERE {fts} MATCH ?1"
            ))?
            .query_map(params![build_fts_or_query(query)], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<(f64, i64)>>>()?;
        ranked.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut path_of = self.conn.prepare_cached(&format!(
            "SELECT fi.path FROM {table} t JOIN files fi ON fi.id = t.file_id \
             WHERE t.id = ?1 AND (?2 IS NULL OR fi.language = ?2)"
        ))?;
        let mut scope: Option<std::collections::HashSet<i64>> = None;
        let (mut out, mut checks) = (Vec::new(), 0);
        for (scanned, (_, id)) in ranked.iter().enumerate() {
            if out.len() >= want || checks == RANKED_SCAN_CAP {
                return Ok((out, scanned, false));
            }
            if checks == RANKED_CHECKS && scope.is_none() {
                scope = self.ids_in_path(table, glob, ranked.len() - scanned, keep)?;
            }
            if seen.contains(id) || scope.as_ref().is_some_and(|scope| !scope.contains(id)) {
                continue;
            }
            checks += 1;
            let path: Option<String> = path_of
                .query_row(params![id, language], |r| r.get(0))
                .optional()?;
            if path.is_some_and(|path| keep(&path)) {
                out.push(*id);
            }
        }
        Ok((out, ranked.len(), true))
    }

    /// Записи `table` в файлах, чей путь пропускает `keep`. `None` — отбор по файлам не
    /// окупится: под буквальным началом образца их больше `cap`, а без начала пришлось
    /// бы просмотреть пути всех файлов ради меньшего числа совпадений.
    fn ids_in_path(
        &self,
        table: &str,
        glob: &str,
        cap: usize,
        keep: &dyn Fn(&str) -> bool,
    ) -> Result<Option<std::collections::HashSet<i64>>> {
        let files = match self.files_under_glob(glob, cap, keep)? {
            Some(files) => files,
            None if glob_prefixes(glob).is_some() => return Ok(None),
            None => {
                let total: i64 = self
                    .conn
                    .query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
                if usize::try_from(total).unwrap_or(usize::MAX) / 8 > cap {
                    return Ok(None);
                }
                let Some(files) = self.files_kept(cap, keep)? else {
                    return Ok(None);
                };
                files
            }
        };
        let mut in_file = self
            .conn
            .prepare_cached(&format!("SELECT id FROM {table} WHERE file_id = ?1"))?;
        let mut ids = std::collections::HashSet::new();
        for file in files {
            for id in in_file.query_map(params![file], |r| r.get::<_, i64>(0))? {
                ids.insert(id?);
            }
        }
        Ok(Some(ids))
    }

    /// Файлы, чей путь пропускает `keep`; `None` — их больше `cap`.
    fn files_kept(&self, cap: usize, keep: &dyn Fn(&str) -> bool) -> Result<Option<Vec<i64>>> {
        let mut stmt = self.conn.prepare_cached("SELECT id, path FROM files")?;
        let mut rows = stmt.query([])?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            if keep(row.get_ref(1)?.as_str()?) {
                if ids.len() == cap {
                    return Ok(None);
                }
                ids.push(row.get(0)?);
            }
        }
        Ok(Some(ids))
    }

    /// Строка определения `name` в файле `path`. Тела одноимённых не читаются.
    pub(crate) fn definition_line(&self, name: &str, path: &str) -> Result<Option<usize>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT p.line_start FROM files f JOIN functions p ON p.file_id = f.id \
             WHERE f.path = ?1 AND p.name = ?2 ORDER BY p.id LIMIT 1",
        )?;
        let line: Option<i64> = stmt
            .query_row(params![path, name], |r| r.get(0))
            .optional()?;
        Ok(line.and_then(|line| usize::try_from(line).ok()))
    }

    /// Функции по `id` в их порядке.
    pub(crate) fn functions_by_ids(&self, ids: &[i64]) -> Result<Vec<FunctionRecord>> {
        let mut one = self.conn.prepare(&format!(
            "SELECT {} FROM functions f WHERE f.id = ?1",
            function_columns("f.")
        ))?;
        ids.iter()
            .map(|id| {
                one.query_row(params![id], row_to_function)
                    .map_err(Into::into)
            })
            .collect()
    }

    /// Классы по `id` в их порядке.
    pub(crate) fn classes_by_ids(&self, ids: &[i64]) -> Result<Vec<ClassRecord>> {
        let mut one = self.conn.prepare(CLASS_BY_ID_SQL)?;
        ids.iter()
            .map(|id| one.query_row(params![id], row_to_class).map_err(Into::into))
            .collect()
    }

    /// Выдача [`search_classes`](Self::search_classes) в чистом порядке `bm25` —
    /// зеркало [`search_functions_by_rank`](Self::search_functions_by_rank).
    #[cfg(test)]
    pub(crate) fn search_classes_by_rank(
        &self,
        query: &str,
        limit: usize,
        language: Option<&str>,
    ) -> Result<Vec<ClassRecord>> {
        if language.is_none() {
            let ids = self.fts_ranked_ids("fts_classes", "10.0, 2.0, 1.0", query, limit)?;
            if let Some(rows) = self.load_in_order(CLASS_BY_ID_SQL, &ids, row_to_class)? {
                return Ok(rows);
            }
        }
        self.search_classes_ordered(query, limit, 0, language, false)
    }

    /// Классы с точным именем запроса — зеркало
    /// [`search_functions_named`](Self::search_functions_named).
    pub(crate) fn search_classes_named(
        &self,
        query: &str,
        language: Option<&str>,
        want: usize,
        glob: &str,
        keep: &dyn Fn(&str) -> bool,
    ) -> Result<Vec<ClassRecord>> {
        let Some(exact) = ExactName::of(query) else {
            return Ok(Vec::new());
        };
        let ids = self.exact_name_ids(
            &CLASSES_NAMED_SQL,
            query,
            language,
            &exact,
            want,
            glob,
            keep,
        )?;
        let mut one = self.conn.prepare(CLASS_BY_ID_SQL)?;
        ids.into_iter()
            .map(|id| one.query_row(params![id], row_to_class).map_err(Into::into))
            .collect()
    }

    fn search_classes_ordered(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
        language: Option<&str>,
        exact_first: bool,
    ) -> Result<Vec<ClassRecord>> {
        let safe_query = build_fts_or_query(query);
        let exact = exact_first.then(|| ExactName::of(query)).flatten();
        let (key, min_len, max_len) = exact_name_params(exact.as_ref());
        match language {
            Some(lang) => {
                let mut stmt = self.conn.prepare(
                    "SELECT c.id, c.file_id, c.name, c.line_start, c.line_end,
                            c.bases, c.docstring, c.body, c.node_hash
                     FROM fts_classes ft
                     JOIN classes c ON c.id = ft.rowid
                     JOIN files fi ON fi.id = c.file_id
                     WHERE fts_classes MATCH ?1 AND fi.language = ?2
                     ORDER BY CASE WHEN length(c.name) BETWEEN ?5 AND ?6
                                   THEN lower(unicode_nfc(c.name)) = ?4 ELSE 0 END DESC,
                              bm25(fts_classes, 10.0, 2.0, 1.0), c.id
                     LIMIT ?3 OFFSET ?7",
                )?;
                let rows = stmt.query_map(
                    params![
                        safe_query,
                        lang,
                        sql_int(limit),
                        key,
                        min_len,
                        max_len,
                        sql_int(offset)
                    ],
                    row_to_class,
                )?;
                rows.map(|r| r.map_err(Into::into)).collect()
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT c.id, c.file_id, c.name, c.line_start, c.line_end,
                            c.bases, c.docstring, c.body, c.node_hash
                     FROM fts_classes ft
                     JOIN classes c ON c.id = ft.rowid
                     WHERE fts_classes MATCH ?1
                     ORDER BY CASE WHEN length(c.name) BETWEEN ?4 AND ?5
                                   THEN lower(unicode_nfc(c.name)) = ?3 ELSE 0 END DESC,
                              bm25(fts_classes, 10.0, 2.0, 1.0), c.id
                     LIMIT ?2 OFFSET ?6",
                )?;
                let rows = stmt.query_map(
                    params![
                        safe_query,
                        sql_int(limit),
                        key,
                        min_len,
                        max_len,
                        sql_int(offset)
                    ],
                    row_to_class,
                )?;
                rows.map(|r| r.map_err(Into::into)).collect()
            }
        }
    }

    /// Построить компактную вырезку вокруг первого совпадения для search_text.
    /// На contentless-указателе snippet() недоступен (текста при нём нет),
    /// поэтому фрагмент собираем сами из разжатого текста: первый «словный»
    /// токен запроса, поиск без учёта регистра, окно ~80 байт до/после
    /// (с выравниванием на границы символов) и маркер «…».
    fn build_text_snippet(content: &str, query: &str) -> String {
        const WIN: usize = 80;
        let token = query
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .find(|t| !t.is_empty())
            .unwrap_or("");
        let needle = token.to_lowercase();
        let center = if needle.is_empty() {
            0
        } else {
            content.to_lowercase().find(&needle).unwrap_or(0)
        }
        .min(content.len());
        let mut start = center.saturating_sub(WIN);
        let mut end = (center + needle.len() + WIN).min(content.len());
        while start > 0 && !content.is_char_boundary(start) {
            start -= 1;
        }
        while end < content.len() && !content.is_char_boundary(end) {
            end += 1;
        }
        let core = content[start..end]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let mut s = String::new();
        if start > 0 {
            s.push('…');
        }
        s.push_str(&core);
        if end < content.len() {
            s.push('…');
        }
        s
    }

    /// Полнотекстовый поиск по текстовым файлам; возвращает (path, фрагмент контента).
    /// Указатель `fts_text_files` теперь contentless → `snippet()` недоступен:
    /// берём rowid (=file_id) + путь по rank, затем строим вырезку в Rust из
    /// разжатого `text_contents`.
    pub fn search_text(
        &self,
        query: &str,
        limit: usize,
        language: Option<&str>,
    ) -> Result<Vec<(String, String)>> {
        Ok(self.search_text_page(query, limit, 0, language)?.0)
    }

    /// Выдача [`search_text`](Self::search_text) и признак, что совпадений больше
    /// `limit`. Содержимое лишнего файла не читается.
    pub(crate) fn search_text_page(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
        language: Option<&str>,
    ) -> Result<(Vec<(String, String)>, bool)> {
        let safe_query = build_fts_or_query(query);
        let probe = sql_int(limit.saturating_add(1));
        let mut hits: Vec<(i64, String)> = match language {
            Some(lang) => {
                let mut stmt = self.conn.prepare(
                    "SELECT ft.rowid, fi.path
                     FROM fts_text_files ft
                     JOIN files fi ON fi.id = ft.rowid
                     WHERE fts_text_files MATCH ?1 AND fi.language = ?2
                     ORDER BY rank, ft.rowid
                     LIMIT ?3 OFFSET ?4",
                )?;
                let rows = stmt
                    .query_map(params![safe_query, lang, probe, sql_int(offset)], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })?;
                rows.map(|r| r.map_err(Into::into))
                    .collect::<Result<Vec<_>>>()?
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT ft.rowid, fi.path
                     FROM fts_text_files ft
                     JOIN files fi ON fi.id = ft.rowid
                     WHERE fts_text_files MATCH ?1
                     ORDER BY rank, ft.rowid
                     LIMIT ?2 OFFSET ?3",
                )?;
                let rows = stmt.query_map(params![safe_query, probe, sql_int(offset)], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?;
                rows.map(|r| r.map_err(Into::into))
                    .collect::<Result<Vec<_>>>()?
            }
        };
        let more = hits.len() > limit;
        hits.truncate(limit);
        Ok((self.text_snippets(hits, query)?, more))
    }

    /// Выдача [`search_text`](Self::search_text) по файлам, чей путь пропускает
    /// `keep`: `limit` записей со смещения `offset` и признак, что есть ещё.
    /// Содержимое читается только у отданных файлов.
    pub(crate) fn search_text_in_path(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
        language: Option<&str>,
        keep: &dyn Fn(&str) -> bool,
    ) -> Result<(Vec<(String, String)>, bool)> {
        let mut stmt = self.conn.prepare(
            "SELECT ft.rowid, fi.path
             FROM fts_text_files ft
             JOIN files fi ON fi.id = ft.rowid
             WHERE fts_text_files MATCH ?1 AND (?2 IS NULL OR fi.language = ?2)
             ORDER BY rank, ft.rowid",
        )?;
        let mut rows = stmt.query(params![build_fts_or_query(query), language])?;
        let (mut skipped, mut hits) = (0, Vec::new());
        while let Some(row) = rows.next()? {
            let path: String = row.get(1)?;
            if !keep(&path) {
                continue;
            }
            if skipped < offset {
                skipped += 1;
            } else if hits.len() < limit {
                hits.push((row.get(0)?, path));
            } else {
                return Ok((self.text_snippets(hits, query)?, true));
            }
        }
        Ok((self.text_snippets(hits, query)?, false))
    }

    fn text_snippets(
        &self,
        hits: Vec<(i64, String)>,
        query: &str,
    ) -> Result<Vec<(String, String)>> {
        let mut out: Vec<(String, String)> = Vec::with_capacity(hits.len());
        for (file_id, path) in hits {
            let snippet = match self.read_text_content(file_id)? {
                Some(content) => Self::build_text_snippet(&content, query),
                None => String::new(),
            };
            out.push((path, snippet));
        }
        Ok(out)
    }

    /// Поиск подстроки или regex в телах функций и классов.
    ///
    /// `pattern` — буквальная подстрока (регистр не учитывается, подстановочных
    /// знаков нет), `regex_pattern` — регулярное выражение. Указать одно из двух;
    /// если заданы оба, действует `pattern`.
    /// Возвращает список совпадений с путём, именем и строками.
    pub fn grep_body(
        &self,
        pattern: Option<&str>,
        regex_pattern: Option<&str>,
        language: Option<&str>,
        limit: usize,
    ) -> Result<Vec<GrepBodyMatch>> {
        // Оба критерия сразу: тела отбирает `pattern`, поэтому и строки ищет он.
        let regex_pattern = regex_pattern.filter(|_| pattern.is_none());
        let (body_condition, body_param) = match (pattern, regex_pattern) {
            (Some(p), _) => ("body REGEXP ?1".to_string(), body_substring_param(p)),
            (_, Some(r)) => ("body REGEXP ?1".to_string(), r.to_string()),
            _ => anyhow::bail!("Необходимо указать pattern или regex"),
        };

        let sql = match language {
            Some(_) => format!(
                "SELECT fi.path, fn.name, 'function' as kind, fn.line_start, fn.line_end, fn.body
                 FROM functions fn
                 JOIN files fi ON fi.id = fn.file_id
                 WHERE fn.{cond} AND fi.language = ?2
                 UNION ALL
                 SELECT fi.path, c.name, 'class' as kind, c.line_start, c.line_end, c.body
                 FROM classes c
                 JOIN files fi ON fi.id = c.file_id
                 WHERE c.{cond} AND fi.language = ?2
                 ORDER BY 1, 4, 3, 2, 5
                 LIMIT ?3",
                cond = body_condition
            ),
            None => format!(
                "SELECT fi.path, fn.name, 'function' as kind, fn.line_start, fn.line_end, fn.body
                 FROM functions fn
                 JOIN files fi ON fi.id = fn.file_id
                 WHERE fn.{cond}
                 UNION ALL
                 SELECT fi.path, c.name, 'class' as kind, c.line_start, c.line_end, c.body
                 FROM classes c
                 JOIN files fi ON fi.id = c.file_id
                 WHERE c.{cond}
                 ORDER BY 1, 4, 3, 2, 5
                 LIMIT ?2",
                cond = body_condition
            ),
        };

        /// Промежуточный результат SQL-запроса grep_body (с телом для построчного поиска)
        struct GrepBodyRaw {
            file_path: String,
            name: String,
            kind: String,
            line_start: usize,
            line_end: usize,
            body: String,
        }

        let row_mapper = |row: &rusqlite::Row| -> rusqlite::Result<GrepBodyRaw> {
            Ok(GrepBodyRaw {
                file_path: row.get(0)?,
                name: row.get(1)?,
                kind: row.get(2)?,
                line_start: row.get::<_, i64>(3)? as usize,
                line_end: row.get::<_, i64>(4)? as usize,
                body: row.get(5)?,
            })
        };

        let mut stmt = self.conn.prepare(&sql)?;
        let raw_results: Vec<GrepBodyRaw> = match language {
            Some(lang) => {
                let rows = stmt.query_map(params![body_param, lang, limit as i64], row_mapper)?;
                rows.map(|r| r.map_err(Into::into))
                    .collect::<Result<Vec<_>>>()?
            }
            None => {
                let rows = stmt.query_map(params![body_param, limit as i64], row_mapper)?;
                rows.map(|r| r.map_err(Into::into))
                    .collect::<Result<Vec<_>>>()?
            }
        };

        // Компилируем regex один раз (если задан)
        let compiled_re = regex_pattern
            .map(regex::Regex::new)
            .transpose()
            .context("grep_body: невалидный regex")?;

        // Построчный поиск совпадений внутри тел
        let results = raw_results
            .into_iter()
            .map(|raw| {
                let mut all_match_lines = Vec::new();
                for (i, line) in raw.body.lines().enumerate() {
                    let matched = if let Some(ref re) = compiled_re {
                        re.is_match(line)
                    } else if let Some(p) = pattern {
                        // Без учёта регистра, аналогично LIKE
                        line.to_lowercase().contains(&p.to_lowercase())
                    } else {
                        false
                    };
                    if matched {
                        all_match_lines.push(raw.line_start + i);
                    }
                }
                let total = all_match_lines.len();
                let match_lines: Vec<usize> = all_match_lines.into_iter().take(3).collect();
                let match_count = if total > 3 { Some(total) } else { None };
                GrepBodyMatch {
                    file_path: raw.file_path,
                    name: raw.name,
                    kind: raw.kind,
                    line_start: raw.line_start,
                    line_end: raw.line_end,
                    match_lines,
                    match_count,
                    context: Vec::new(),
                }
            })
            .collect();

        Ok(results)
    }

    /// Найти функции по точному имени
    pub fn get_function_by_name(&self, name: &str) -> Result<Vec<FunctionRecord>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {} FROM functions WHERE name = ?1 ORDER BY id",
            function_columns("")
        ))?;
        let rows = stmt.query_map(params![name], row_to_function)?;
        let exact: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
        if !exact.is_empty() {
            return Ok(exact);
        }
        let normalized: String = name.nfc().collect();
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {} FROM functions WHERE unicode_nfc(name) = ?1 ORDER BY id",
            function_columns("")
        ))?;
        let rows = stmt.query_map(params![normalized], row_to_function)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Найти классы по точному имени
    pub fn get_class_by_name(&self, name: &str) -> Result<Vec<ClassRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, file_id, name, line_start, line_end,
                    bases, docstring, body, node_hash
             FROM classes WHERE name = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![name], row_to_class)?;
        let exact: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
        if !exact.is_empty() {
            return Ok(exact);
        }
        let normalized: String = name.nfc().collect();
        let mut stmt = self.conn.prepare(
            "SELECT id, file_id, name, line_start, line_end,
                    bases, docstring, body, node_hash
             FROM classes WHERE unicode_nfc(name) = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![normalized], row_to_class)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Регистронезависимый поиск функций по имени — FALLBACK для
    /// [`get_function_by_name`] при пустом точном совпадении. Точное сравнение
    /// (`WHERE name = ?1`, idx_functions_name) в SQLite побайтовое — регистр
    /// кириллицы НЕ фолдится, поэтому `ЗаполнитьЖурнал` ≠ `заполнитьжурнал`.
    /// FTS5-токенайзер unicode61 регистр кириллицы фолдит, поэтому кандидатов
    /// берём через `search_functions` (имя — самый весомый столбец bm25),
    /// затем оставляем строгое ci-равенство имени в Rust (FTS матчит токенами,
    /// фильтр отсекает лишние совпадения по телу/подстроке). Дорогой путь
    /// оправдан: исполняется лишь когда точный поиск уже вернул 0.
    pub fn get_function_by_name_ci(&self, name: &str) -> Result<Vec<FunctionRecord>> {
        let want = name.to_lowercase();
        // Кандидаты — только по столбцу имени и без предела: при поиске по всем
        // столбцам частое имя набирает первые места телами, где оно вызывается,
        // и определения за пределами первой сотни молча терялись.
        let Some(phrase) = fts_name_phrase(name) else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {}
             FROM fts_functions ft
             JOIN functions f ON f.id = ft.rowid
             WHERE fts_functions MATCH ?1
             ORDER BY ft.rowid",
            function_columns("f.")
        ))?;
        let rows = stmt.query_map(params![phrase], row_to_function)?;
        let mut found = Vec::new();
        for f in rows {
            let f = f?;
            if f.name.to_lowercase() == want {
                found.push(f);
            }
        }
        Ok(found)
    }

    /// Регистронезависимый поиск классов по имени — зеркало
    /// [`get_function_by_name_ci`]. Fallback для [`get_class_by_name`].
    pub fn get_class_by_name_ci(&self, name: &str) -> Result<Vec<ClassRecord>> {
        let want = name.to_lowercase();
        let Some(phrase) = fts_name_phrase(name) else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare(
            "SELECT c.id, c.file_id, c.name, c.line_start, c.line_end,
                    c.bases, c.docstring, c.body, c.node_hash
             FROM fts_classes ft
             JOIN classes c ON c.id = ft.rowid
             WHERE fts_classes MATCH ?1
             ORDER BY ft.rowid",
        )?;
        let rows = stmt.query_map(params![phrase], row_to_class)?;
        let mut found = Vec::new();
        for c in rows {
            let c = c?;
            if c.name.to_lowercase() == want {
                found.push(c);
            }
        }
        Ok(found)
    }

    /// Другие написания имени переменной 1С. Точное имя уже найдено через
    /// индекс. Здесь читаются уникальные написания с подходящими первыми
    /// буквами. Для найденных имён отбираются язык и путь файла.
    pub(crate) fn find_variable_case_variants(
        &self,
        name: &str,
        include_metadata: bool,
        path_matches: impl Fn(&str) -> bool,
        limit: usize,
    ) -> Result<(Vec<VariableRecord>, bool)> {
        if limit == 0 {
            return Ok((Vec::new(), false));
        }
        let want = name.to_lowercase();
        let Some(first) = want.chars().next() else {
            return Ok((Vec::new(), false));
        };
        let patterns = case_insensitive_name_globs(first);
        let mut names = self
            .conn
            .prepare_cached("SELECT DISTINCT name FROM variables WHERE name GLOB ?1")?;
        let mut records = self.conn.prepare_cached(
            "SELECT v.id, v.file_id, v.name, v.value, v.line, fi.path
             FROM variables v JOIN files fi ON fi.id = v.file_id
             WHERE v.name = ?1 AND (fi.language = 'bsl' OR (?2 AND fi.language = 'xml_1c'))",
        )?;
        let mut found = Vec::new();
        for pattern in patterns {
            let mut names = names.query([pattern])?;
            while let Some(row) = names.next()? {
                if search_support::deadline_expired() {
                    return Ok((found, true));
                }
                let spelling = row.get_ref(0)?.as_str()?;
                if spelling == name || spelling.to_lowercase() != want {
                    continue;
                }
                let mut rows = records.query(params![spelling, include_metadata])?;
                while let Some(row) = rows.next()? {
                    if search_support::deadline_expired() {
                        return Ok((found, true));
                    }
                    if path_matches(row.get_ref(5)?.as_str()?) {
                        found.push(row_to_variable(row)?);
                        if found.len() == limit {
                            return Ok((found, false));
                        }
                    }
                }
            }
        }
        Ok((found, false))
    }

    /// Похожие имена функций для `did_you_mean` при пустом get_function
    /// (после точного и ci-поиска). Кандидаты из двух взаимодополняющих
    /// источников: префикс-LIKE по имени (ловит опечатку в середине/хвосте
    /// слова, которую FTS-токен целиком не сматчит) и FTS (ловит совпадение
    /// по токенам-частям — имена с '_', перестановка слов). Ранжирование —
    /// расстояние Левенштейна к запросу без учёта регистра.
    pub fn suggest_function_names(&self, name: &str, limit: usize) -> Result<Vec<String>> {
        let mut cands = self.names_by_prefix("functions", name)?;
        for f in self.search_functions(name, 50, None)? {
            cands.push(f.name);
        }
        Ok(Self::rank_name_suggestions(name, cands, limit))
    }

    /// Зеркало [`suggest_function_names`] для классов.
    pub fn suggest_class_names(&self, name: &str, limit: usize) -> Result<Vec<String>> {
        let mut cands = self.names_by_prefix("classes", name)?;
        for c in self.search_classes(name, 50, None)? {
            cands.push(c.name);
        }
        Ok(Self::rank_name_suggestions(name, cands, limit))
    }

    /// DISTINCT-имена таблицы (`functions`/`classes` — только внутренние
    /// вызовы, имя таблицы не из пользовательского ввода) по префиксам
    /// запроса, от длинного к короткому (12 → 9 → 6 символов). Длинный
    /// префикс важен на «горячих» началах имён (в 1С тысячи функций на
    /// 'Провер%'/'Заполн%'): короткий префикс с LIMIT набирает случайные
    /// 50 и настоящее имя в пул не попадает. LIKE в SQLite фолдит регистр
    /// только для ASCII, поэтому каждый префикс пробуем в регистровых
    /// вариантах: как есть, нижний, с заглавной первой буквой.
    fn names_by_prefix(&self, table: &str, name: &str) -> Result<Vec<String>> {
        let chars: Vec<char> = name.chars().collect();
        let sql = format!(
            "SELECT DISTINCT name FROM {} WHERE name LIKE ?1 LIMIT 50",
            table
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut out: Vec<String> = Vec::new();
        let mut probed: Vec<String> = Vec::new();
        for len in [12usize, 9, 6] {
            if chars.len() < len && len != 6 {
                continue;
            }
            let prefix: String = chars.iter().take(len.min(chars.len())).collect();
            if prefix.is_empty() {
                break;
            }
            let lower = prefix.to_lowercase();
            let mut first_upper = String::new();
            let mut it = lower.chars();
            if let Some(c) = it.next() {
                first_upper.extend(c.to_uppercase());
                first_upper.push_str(it.as_str());
            }
            for v in [prefix, lower, first_upper] {
                if probed.contains(&v) {
                    continue;
                }
                probed.push(v.clone());
                let rows = stmt.query_map(params![format!("{}%", v)], |r| r.get::<_, String>(0))?;
                out.extend(rows.flatten());
            }
            // Длинный префикс дал достаточный пул точных кандидатов —
            // короткие пробы только зальют его случайным шумом.
            if out.len() >= 60 {
                break;
            }
        }
        Ok(out)
    }

    /// Дедуп кандидатов + сортировка по расстоянию Левенштейна (без учёта
    /// регистра) к запрошенному имени, обрезка до `limit`.
    fn rank_name_suggestions(name: &str, cands: Vec<String>, limit: usize) -> Vec<String> {
        /// Классическое DP; имена короткие, квадратичность не существенна.
        fn levenshtein(a: &str, b: &str) -> usize {
            let a: Vec<char> = a.chars().collect();
            let b: Vec<char> = b.chars().collect();
            let mut prev: Vec<usize> = (0..=b.len()).collect();
            let mut cur = vec![0usize; b.len() + 1];
            for i in 1..=a.len() {
                cur[0] = i;
                for j in 1..=b.len() {
                    let cost = usize::from(a[i - 1] != b[j - 1]);
                    cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
                }
                std::mem::swap(&mut prev, &mut cur);
            }
            prev[b.len()]
        }
        let want = name.to_lowercase();
        let mut uniq: Vec<String> = Vec::new();
        for c in cands {
            if !uniq.contains(&c) {
                uniq.push(c);
            }
        }
        // Порог адекватности: дальше трети длины запроса (мин. 3 правки) —
        // уже не «похожее имя», а шум из общего префикса; лучше пустой
        // did_you_mean, чем пять посторонних имён. Кандидат-«продолжение»
        // (ЗаполнитьЖурналОпераций → …ОперацийМаксимо) не штрафуем за весь
        // хвост: сравниваем голову кандидата длиной запроса, хвост = +1.
        let want_n = want.chars().count();
        let max_dist = (want_n / 3).max(3);
        let mut scored: Vec<(usize, String)> = uniq
            .into_iter()
            .filter_map(|c| {
                let cl = c.to_lowercase();
                let mut d = levenshtein(&cl, &want);
                if cl.chars().count() > want_n {
                    let head: String = cl.chars().take(want_n).collect();
                    d = d.min(levenshtein(&head, &want) + 1);
                }
                (d <= max_dist).then_some((d, c))
            })
            .collect();
        scored.sort_by(|x, y| x.0.cmp(&y.0).then_with(|| x.1.cmp(&y.1)));
        scored.truncate(limit);
        scored.into_iter().map(|(_, c)| c).collect()
    }

    /// Найти все вызовы, где данная функция является caller
    pub fn get_callees(
        &self,
        function_name: &str,
        language: Option<&str>,
    ) -> Result<Vec<CallRecord>> {
        self.get_callees_filtered(function_name, language, None)
    }

    /// Как [`Self::get_callees`], но с фильтром по пути файла-ИСТОЧНИКА вызова.
    ///
    /// `path_glob` — тот же синтаксис, что у `grep_*` и `list_files`: `*`
    /// матчит и `/` (рекурсивно), `**` схлопывается в `*`, `{a,b}` — группы
    /// альтернатив. Фильтр нужен там, где имя неоднозначно: у `Dispose`,
    /// `RunAsync`, `new` вызовы разных классов сливаются в один список, а
    /// различающего поля (класс, тип приёмника) в ребре графа нет — путь файла
    /// остаётся единственным проверяемым отбором (issue #22).
    pub fn get_callees_filtered(
        &self,
        function_name: &str,
        language: Option<&str>,
        path_glob: Option<&str>,
    ) -> Result<Vec<CallRecord>> {
        self.calls_filtered("c.caller", function_name, language, path_glob)
    }

    /// Найти все вызовы, где данная функция является callee
    pub fn get_callers(
        &self,
        function_name: &str,
        language: Option<&str>,
    ) -> Result<Vec<CallRecord>> {
        self.get_callers_filtered(function_name, language, None)
    }

    /// Как [`Self::get_callers`], но с фильтром по пути файла-ИСТОЧНИКА вызова
    /// (обоснование — [`Self::get_callees_filtered`]).
    pub fn get_callers_filtered(
        &self,
        function_name: &str,
        language: Option<&str>,
        path_glob: Option<&str>,
    ) -> Result<Vec<CallRecord>> {
        self.calls_filtered("c.callee", function_name, language, path_glob)
    }

    /// Общий запрос по таблице `calls`: `column` — `c.caller` либо `c.callee`.
    ///
    /// Условия собираются динамически (язык и glob по пути файла), поэтому
    /// плейсхолдеры анонимные (`?`), а привязка — позиционная, в порядке
    /// добавления условий.
    fn calls_filtered(
        &self,
        column: &str,
        function_name: &str,
        language: Option<&str>,
        path_glob: Option<&str>,
    ) -> Result<Vec<CallRecord>> {
        let mut calls = self.calls_exact(column, function_name, language, path_glob)?;
        if language.is_none_or(|lang| lang == "bsl") {
            for alias in bsl_spellings(&self.conn, column.trim_start_matches("c."), function_name)?
            {
                if alias != function_name {
                    calls.extend(self.calls_exact(column, &alias, Some("bsl"), path_glob)?);
                }
            }
        }
        Ok(calls)
    }

    fn calls_exact(
        &self,
        column: &str,
        function_name: &str,
        language: Option<&str>,
        path_glob: Option<&str>,
    ) -> Result<Vec<CallRecord>> {
        let mut conds: Vec<String> = vec![format!("{column} = ?")];
        let mut params_dyn: Vec<Box<dyn rusqlite::ToSql>> =
            vec![Box::new(function_name.to_string())];
        if let Some(lang) = language {
            conds.push("fi.language = ?".to_string());
            params_dyn.push(Box::new(lang.to_string()));
        }
        if let Some(g) = path_glob.filter(|g| !g.trim().is_empty()) {
            // W12-mini: brace-альтернативы `{a,b}` → OR-группа GLOB-условий.
            let variants = expand_glob_variants(g);
            conds.push(format!(
                "({})",
                vec!["unicode_nfc(fi.path) GLOB ?"; variants.len()].join(" OR ")
            ));
            for v in variants {
                params_dyn.push(Box::new(normalize_glob(&v)));
            }
        }
        let sql = format!(
            "SELECT c.id, c.file_id, c.caller, c.callee, c.line FROM calls c \
             JOIN files fi ON fi.id = c.file_id WHERE {} ORDER BY c.id",
            conds.join(" AND ")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let params_refs: Vec<&dyn rusqlite::ToSql> =
            params_dyn.iter().map(|p| p.as_ref()).collect();
        let rows = stmt.query_map(params_refs.as_slice(), row_to_call)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Есть ли в индексе символ с таким именем или функция с таким полным именем.
    pub(crate) fn full_name_known(&self, name: &str) -> Result<bool> {
        if self.symbol_known(name, None)? {
            return Ok(true);
        }
        let hit: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM functions WHERE qualified_name = ?1 LIMIT 1",
                params![name],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hit.is_some())
    }

    /// Кратчайший путь A→B в универсальном графе вызовов (итеративный cycle-safe BFS по `calls`).
    ///
    /// Возвращает рёбра первого найденного пути (BFS, длина ≤ `max_depth`) или
    /// `None`, если пути нет. Это языко-нейтральный аналог BSL-tool'а
    /// `find_path_bsl` (тот ходит по `proc_call_graph` с `call_type`).
    /// `language` — опциональный фильтр по языку файла-источника ребра.
    /// `max_depth` зажимается в [1, 10] для защиты от взрыва на густых графах.
    /// Известен ли символ репозиторию: объявлен как функция либо участвует
    /// в графе вызовов. Второе нужно для внешних имён (библиотечная функция
    /// своего объявления в репозитории не имеет, но в `calls` присутствует).
    /// `language` фильтрует так же, как в `find_call_path` — по языку файла.
    pub(crate) fn symbol_known(&self, name: &str, language: Option<&str>) -> Result<bool> {
        let queries: [&str; 3] = if language.is_some() {
            [
                "SELECT 1 FROM functions f JOIN files fi ON fi.id = f.file_id \
                 WHERE f.name = ?1 AND fi.language = ?2 LIMIT 1",
                "SELECT 1 FROM calls c JOIN files fi ON fi.id = c.file_id \
                 WHERE c.caller = ?1 AND fi.language = ?2 LIMIT 1",
                "SELECT 1 FROM calls c JOIN files fi ON fi.id = c.file_id \
                 WHERE c.callee = ?1 AND fi.language = ?2 LIMIT 1",
            ]
        } else {
            [
                "SELECT 1 FROM functions WHERE name = ?1 LIMIT 1",
                "SELECT 1 FROM calls WHERE caller = ?1 LIMIT 1",
                "SELECT 1 FROM calls WHERE callee = ?1 LIMIT 1",
            ]
        };
        for sql in queries {
            let hit: Option<i64> = match language {
                Some(lang) => self
                    .conn
                    .query_row(sql, params![name, lang], |r| r.get(0))
                    .optional()?,
                None => self
                    .conn
                    .query_row(sql, params![name], |r| r.get(0))
                    .optional()?,
            };
            if hit.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// См. [`CallPathOutcome`]: кроме самого пути возвращает признаки обрыва
    /// обхода, иначе «пути нет» неотличимо от «не досмотрели». Вариант для языков,
    /// где вызов записан без приёмника: определение ищется по имени.
    pub fn find_call_path(
        &self,
        from: &CallNode,
        to: &CallNode,
        max_depth: i64,
        language: Option<&str>,
    ) -> Result<CallPathOutcome> {
        let step = self.steps_by_name(language);
        let callers = || self.callers_as_written(&to.0, language);
        self.find_call_path_with(from, to, max_depth, language, &step, &callers)
    }

    /// Прямые вызыватели по имени, как оно записано в вызове.
    pub fn callers_as_written(&self, name: &str, language: Option<&str>) -> Result<DirectCallers> {
        let mut out = DirectCallers::default();
        for call in self.get_callers(name, language)? {
            out.add(call.caller, call.file_id);
        }
        Ok(out)
    }

    /// Кратчайший путь `from → to`. Узел — функция вместе с файлом определения:
    /// одно имя носят функции многих файлов, и обход по одному имени склеивал их в
    /// цепочку, которой в коде нет (#177). Куда ведёт вызов, решает `step`.
    ///
    /// Первый проход идёт только по однозначным переходам (`step` с `false`). Пути
    /// нет, но выбор был, — второй проход берёт и функции-тёзки: такой путь надо
    /// проверить, см. [`Self::call_is_certain`].
    ///
    /// `callers` перечисляет ВСЕХ, кто вызывает цель напрямую: список спрашивается,
    /// когда путь не нашёлся сразу, и пропущенный вызыватель спрятал бы путь.
    pub fn find_call_path_with(
        &self,
        from: &CallNode,
        to: &CallNode,
        max_depth: i64,
        language: Option<&str>,
        step: &dyn Fn(&CallSite<'_>, bool) -> Result<CallStep>,
        callers: &dyn Fn() -> Result<DirectCallers>,
    ) -> Result<CallPathOutcome> {
        // Путь к самому себе — пустая цепочка рёбер, но только если символ
        // репозиторию известен. Без этой проверки find_path("X","X") отвечал
        // found=true для любой выдумки, то есть утверждал наличие пути между
        // символами, которых в репозитории нет.
        if from.0 == to.0 && (to.1.is_none() || from.1 == to.1) {
            return Ok(CallPathOutcome {
                path: self.call_node_known(from, language)?.then(Vec::new),
                nodes_capped: false,
                depth_exhausted: false,
            });
        }
        let depth = max_depth.clamp(1, 10);
        let mut near: Option<DirectCallers> = None;
        let mut walk = |namesakes| {
            self.walk_call_path(
                from, to, depth, language, step, namesakes, callers, &mut near,
            )
        };
        let (outcome, uncertain) = walk(false)?;
        if outcome.path.is_some() || !uncertain {
            return Ok(outcome);
        }
        Ok(walk(true)?.0)
    }

    /// Имя процедуры 1С так, как оно объявлено, а без объявления — как записано в
    /// вызовах: язык регистр не различает. Точное имя, в том числе из кода на другом
    /// языке, не меняется.
    pub(crate) fn bsl_declared_name(&self, name: &str) -> Result<String> {
        let exists = |sql: &str, name: &str| -> Result<bool> {
            Ok(self.conn.prepare_cached(sql)?.exists([name])?)
        };
        if exists("SELECT 1 FROM functions WHERE name = ?1", name)? {
            return Ok(name.to_string());
        }
        for spelling in bsl_spellings(&self.conn, "function", name)? {
            let declared = exists(
                "SELECT 1 FROM functions p JOIN files f ON f.id = p.file_id \
                 WHERE p.name = ?1 AND f.language = 'bsl'",
                &spelling,
            )?;
            if declared {
                let elsewhere = exists(
                    "SELECT 1 FROM calls c JOIN files f ON f.id = c.file_id \
                     WHERE c.callee = ?1 AND f.language <> 'bsl'",
                    name,
                )?;
                return Ok(if elsewhere {
                    name.to_string()
                } else {
                    spelling
                });
            }
        }
        for column in ["callee", "caller"] {
            // Точное написание, если оно есть, идёт первым.
            if let Some(spelling) = bsl_spellings(&self.conn, column, name)?.into_iter().next() {
                return Ok(spelling);
            }
        }
        Ok(name.to_string())
    }

    /// Имя процедуры файла BSL `file_id` так, как оно в нём объявлено.
    pub(crate) fn bsl_declared_in_file(&self, file_id: i64, name: &str) -> Result<Option<String>> {
        if !self.functions_in_file(file_id, name)?.is_empty() {
            return Ok(Some(name.to_string()));
        }
        let folded = name.to_lowercase();
        let mut stmt = self.conn.prepare_cached(
            "SELECT p.name FROM functions p JOIN files f ON f.id = p.file_id \
             WHERE p.file_id = ?1 AND f.language = 'bsl' AND length(p.name) = length(?2) \
               AND lower(p.name) = ?2 ORDER BY p.line_start LIMIT 1",
        )?;
        let found = stmt.query_row(params![file_id, folded], |r| r.get(0));
        Ok(found.optional()?)
    }

    /// Одно ли это имя в файле `file_id`: в BSL регистр не важен.
    fn same_name_in(&self, file_id: i64, a: &str, b: &str) -> bool {
        let folded = |s: &str| s.chars().flat_map(char::to_lowercase).collect::<String>();
        a == b
            || a.chars().count() == b.chars().count()
                && folded(a) == folded(b)
                && self
                    .conn
                    .prepare_cached("SELECT 1 FROM files WHERE id = ?1 AND language = 'bsl'")
                    .and_then(|mut stmt| stmt.exists([file_id]))
                    .unwrap_or(false)
    }

    /// Известен ли узел: по имени — [`Self::symbol_known`], с файлом — функция
    /// определена в нём либо из неё есть вызовы.
    pub(crate) fn call_node_known(&self, node: &CallNode, language: Option<&str>) -> Result<bool> {
        match node.1 {
            None => self.symbol_known(&node.0, language),
            Some(file) => Ok(!self.functions_in_file(file, &node.0)?.is_empty()
                || !self.calls_in_file(file, "caller", &node.0)?.is_empty()),
        }
    }

    /// Один проход в ширину. Второе значение — встретился ли неоднозначный переход.
    #[allow(clippy::too_many_arguments)]
    fn walk_call_path(
        &self,
        from: &CallNode,
        to: &CallNode,
        depth_limit: i64,
        language: Option<&str>,
        step: &dyn Fn(&CallSite<'_>, bool) -> Result<CallStep>,
        namesakes: bool,
        callers: &dyn Fn() -> Result<DirectCallers>,
        near: &mut Option<DirectCallers>,
    ) -> Result<(CallPathOutcome, bool)> {
        use std::collections::{HashMap, HashSet, VecDeque};
        // Каждый узел разворачивается ровно один раз, поэтому циклы и кратные рёбра
        // (один и тот же вызов на разных строках) не дают экспоненциального взрыва.
        // NODE_CAP — предохранитель против патологически больших подграфов.
        const NODE_CAP: usize = 200_000;
        // После стольких раскрытых узлов спрашиваем, кто вызывает цель: близкий путь
        // находится раньше, а у популярной цели вызывателей десятки тысяч.
        const ASK_CALLERS_AFTER: usize = 200;
        // Как пришли в узел: предшественник, файл и строка вызова, вызов как записан.
        type Came = (CallNode, i64, i64, String);
        let mut visited: HashSet<CallNode> = HashSet::from([from.clone()]);
        let mut parent: HashMap<CallNode, Came> = HashMap::new();
        let mut queue: VecDeque<(CallNode, i64)> = VecDeque::from([(from.clone(), 0)]);
        // Узлы, которые вызывают цель сами, раскрываются вне очереди: первый такой
        // узел и даёт кратчайший путь.
        let mut ready: VecDeque<(CallNode, i64)> = VecDeque::new();
        let mut expanded = 0usize;
        let mut hit: Option<CallNode> = None;
        let (mut nodes_capped, mut depth_exhausted, mut uncertain) = (false, false, false);
        'bfs: while let Some((node, d)) = ready.pop_front().or_else(|| queue.pop_front()) {
            if d >= depth_limit {
                depth_exhausted = true;
                continue;
            }
            if near.is_none() && expanded >= ASK_CALLERS_AFTER {
                let list = near.insert(callers()?);
                if list.nodes.is_empty() {
                    // Цель никто не вызывает: пути нет ни при какой глубине.
                    (depth_exhausted, uncertain) = (false, false);
                    break;
                }
                queue.push_front((node, d));
                let (first, rest) = queue.drain(..).partition(|(n, _)| list.contains(n));
                (ready, queue) = (first, rest);
                continue;
            }
            // С последнего уровня можно попасть только в саму цель.
            if d + 1 == depth_limit && near.as_ref().is_some_and(|n| !n.contains(&node)) {
                depth_exhausted = true;
                continue;
            }
            expanded += 1;
            let calls = match node.1 {
                Some(file) => self.calls_in_file(file, "caller", &node.0)?,
                None => self.get_callees(&node.0, language)?,
            };
            for call in calls {
                let site = CallSite {
                    file_id: call.file_id,
                    caller: &node.0,
                    callee: &call.callee,
                    line: call.line as i64,
                };
                let by_name = || (call.callee.clone(), None);
                let targets = match step(&site, namesakes)? {
                    CallStep::Definition(name, file, certain) => {
                        uncertain |= !certain;
                        vec![((name, Some(file)), true)]
                    }
                    CallStep::Definitions(found) => found
                        .into_iter()
                        .map(|(name, file)| ((name, Some(file)), true))
                        .collect(),
                    CallStep::Name => vec![(by_name(), true)],
                    CallStep::Leaf => vec![(by_name(), false)],
                    CallStep::Namesakes => {
                        uncertain = true;
                        vec![(by_name(), namesakes)]
                    }
                };
                for (next, onward) in targets {
                    // Корень без файла уже раскрыт по всем своим определениям.
                    if (next.0 == from.0 && from.1.is_none()) || visited.contains(&next) {
                        continue;
                    }
                    let found = match to.1 {
                        None => {
                            let same = |name: &str| self.same_name_in(call.file_id, name, &to.0);
                            same(&next.0) || same(&call.callee)
                        }
                        Some(file) => next.0 == to.0 && next.1.map_or(onward, |f| f == file),
                    };
                    if !found && !onward {
                        continue;
                    }
                    visited.insert(next.clone());
                    let came = (
                        node.clone(),
                        call.file_id,
                        call.line as i64,
                        call.callee.clone(),
                    );
                    parent.insert(next.clone(), came);
                    if found {
                        hit = Some(next);
                        break 'bfs;
                    }
                    if visited.len() >= NODE_CAP {
                        nodes_capped = true;
                        break 'bfs;
                    }
                    if near.as_ref().is_some_and(|n| n.contains(&next)) {
                        ready.push_back((next, d + 1));
                    } else {
                        queue.push_back((next, d + 1));
                    }
                }
            }
        }
        // Путь собирается от цели назад.
        let path = hit.map(|mut cur| {
            let mut chain: Vec<CallEdge> = Vec::new();
            while let Some((prev, file_id, line, written)) = parent.get(&cur) {
                let file_path = |id: i64| self.get_path_by_file_id(id).ok().flatten();
                chain.push(CallEdge {
                    caller: prev.0.clone(),
                    callee: written.clone(),
                    line: *line,
                    path: file_path(*file_id),
                    callee_path: cur.1.filter(|def| def != file_id).and_then(file_path),
                });
                cur = prev.clone();
            }
            chain.reverse();
            chain
        });
        let outcome = CallPathOutcome {
            path,
            nodes_capped,
            depth_exhausted,
        };
        Ok((outcome, uncertain))
    }

    /// Переходы по имени — для языков, где приёмник вызова не записан. Своя функция
    /// файла вероятнее чужой, а единственная в репозитории сомнений не оставляет.
    pub fn steps_by_name<'a>(
        &'a self,
        language: Option<&'a str>,
    ) -> impl Fn(&CallSite<'_>, bool) -> Result<CallStep> + 'a {
        use std::cell::RefCell;
        use std::collections::HashMap;
        let places: RefCell<HashMap<String, Vec<i64>>> = Default::default();
        let sources: RefCell<HashMap<i64, Option<String>>> = Default::default();
        move |site, namesakes| {
            let known = places.borrow().get(site.callee).cloned();
            let files = match known {
                Some(files) => files,
                None => {
                    let files = self.definition_files(site.callee, language)?;
                    let mut places = places.borrow_mut();
                    places.insert(site.callee.to_string(), files.clone());
                    files
                }
            };
            let own = files.contains(&site.file_id)
                || files.len() > 1
                    && !self
                        .functions_in_file(site.file_id, site.callee)?
                        .is_empty();
            let name = || site.callee.to_string();
            Ok(match files[..] {
                [] => CallStep::Name,
                [file] => CallStep::Definition(name(), file, true),
                _ if !own => CallStep::Namesakes,
                _ if !namesakes => CallStep::Definition(name(), site.file_id, false),
                _ => {
                    let mut sources = sources.borrow_mut();
                    let source = match sources.entry(site.file_id) {
                        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                        std::collections::hash_map::Entry::Vacant(e) => e.insert(
                            self.read_file_content(site.file_id)?
                                .and_then(|(text, _)| text),
                        ),
                    };
                    if called_without_receiver(source.as_deref(), site.line, site.callee) {
                        CallStep::Definition(name(), site.file_id, true)
                    } else {
                        CallStep::Namesakes
                    }
                }
            })
        }
    }

    /// До двух файлов, где определена функция с этим именем: одного хватает, чтобы
    /// продолжить путь, двух — чтобы узнать о неоднозначности.
    fn definition_files(&self, name: &str, language: Option<&str>) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT fn.file_id FROM functions fn JOIN files f ON f.id = fn.file_id \
             WHERE fn.name = ?1 AND (?2 IS NULL OR f.language = ?2) LIMIT 2",
        )?;
        let rows = stmt.query_map(params![name, language], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Точно ли вызов `name` со строки `line` файла `file_id` ведёт в `target`
    /// (`None` — определение не выбрано). Для языков без записанного приёмника:
    /// имя единственное либо это вызов без приёмника единственной функции своего файла.
    pub(crate) fn call_is_certain(
        &self,
        file_id: i64,
        line: i64,
        name: &str,
        target: Option<i64>,
    ) -> Result<bool> {
        if self.definition_places(name, 1)?.0 < 2 {
            return Ok(true);
        }
        if target != Some(file_id) || self.functions_in_file(file_id, name)?.len() > 1 {
            return Ok(false);
        }
        let source = self.read_file_content(file_id)?.and_then(|(text, _)| text);
        Ok(called_without_receiver(source.as_deref(), line, name))
    }

    /// Дерево вызовов от корня `root` на глубину `max_depth` (recursive CTE по
    /// `calls`). `down = true` — обход callee-рёбер (что в итоге вызывает root
    /// вглубь); `down = false` — caller-рёбер (кто в итоге вызывает root).
    ///
    /// Возвращает рёбра с глубиной от корня (1 = прямые рёбра) и флаг
    /// `truncated` (если число рёбер достигло `max_nodes`). `max_depth`
    /// зажимается в [1, 10], `max_nodes` — в [1, 5000]. UNION дедуплицирует
    /// повторы рёбер между ветками и ограничивает циклы (глубиной).
    pub fn get_call_tree(
        &self,
        root: &str,
        down: bool,
        max_depth: i64,
        max_nodes: i64,
        language: Option<&str>,
    ) -> Result<(Vec<CallTreeEdge>, bool)> {
        let depth = max_depth.clamp(1, 10);
        let cap = max_nodes.clamp(1, CALL_TREE_MAX_EDGES);
        // Берём cap+1 строк, чтобы понять, обрезали ли результат.
        let fetch = cap + 1;
        // node — следующая вершина обхода; стартовая колонка и направление
        // join зависят от `down`.
        let node_recur = if down { "c.callee" } else { "c.caller" };
        let start_col = if down { "caller" } else { "callee" };
        let join_recur = if down {
            "c.caller = t.node"
        } else {
            "c.callee = t.node"
        };
        let (anchor_join, lang_filter, recur_join) = if language.is_some() {
            (
                " JOIN files fi ON fi.id = c.file_id",
                " AND fi.language = ?4",
                " JOIN files fi ON fi.id = c.file_id AND fi.language = ?4",
            )
        } else {
            ("", "", "")
        };
        let node_anchor = if down { "c.callee" } else { "c.caller" };
        let sql = format!(
            "
            WITH RECURSIVE tree(node, depth, caller, callee, line, file_id) AS (
                SELECT {node_anchor}, 1, c.caller, c.callee, c.line, c.file_id
                  FROM calls c{anchor_join}
                 WHERE c.{start_col} = ?1{lang_filter}
                UNION
                SELECT {node_recur}, t.depth + 1, c.caller, c.callee, c.line, c.file_id
                  FROM tree t
                  JOIN calls c ON {join_recur}{recur_join}
                 WHERE t.depth < ?2
            )
            SELECT caller, callee, line, depth, file_id FROM tree
            ORDER BY depth, caller, callee, line, file_id LIMIT ?3
            "
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let map_row = |r: &rusqlite::Row<'_>| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        };
        let mut raw: Vec<(String, String, i64, i64, i64)> = if let Some(lang) = language {
            stmt.query_map(params![root, depth, fetch, lang], map_row)?
                .collect::<rusqlite::Result<_>>()?
        } else {
            stmt.query_map(params![root, depth, fetch], map_row)?
                .collect::<rusqlite::Result<_>>()?
        };
        let truncated = raw.len() as i64 > cap;
        if truncated {
            raw.truncate(cap as usize);
        }
        // Резолв пути файла-источника каждого ребра (различает одноимённые
        // функции из разных файлов — то же, что в get_callers/find_path).
        let rows: Vec<CallTreeEdge> = raw
            .into_iter()
            .map(|(caller, callee, line, depth, file_id)| CallTreeEdge {
                caller,
                callee,
                line,
                depth,
                path: self.get_path_by_file_id(file_id).ok().flatten(),
                callee_path: None,
            })
            .collect();
        Ok((rows, truncated))
    }

    /// Дерево вызовов для языков, где вызов записан с приёмником (1С): обход по
    /// уровням с памятью о посещённых процедурах.
    ///
    /// Узел — процедура вместе с файлом определения: одно имя носят процедуры
    /// многих модулей, и по имени без файла в дерево попадали чужие ветви (#151).
    /// Корень задан только именем, поэтому первый уровень собирается по всем
    /// определениям этого имени. Вниз — вызовы из файла узла, адрес даёт `bind`
    /// (имя и файл определения) по файлу, вызывающей, записи вызова и строке;
    /// вызов без адреса остаётся листом, с несколькими — даёт ребро на каждый. Вверх —
    /// `callers_of(имя, file_id)`: вызывающие именно этого определения, а для
    /// корня (`None`) — добавка к вызовам по имени.
    ///
    /// `callee` ребра — имя узла, а не запись с приёмником: иначе дерево не
    /// связать по уровням.
    pub fn call_tree_walk(
        &self,
        root: &str,
        down: bool,
        max_depth: i64,
        max_nodes: i64,
        callers_of: &dyn Fn(&str, Option<i64>) -> Vec<CallRecord>,
        bind: &dyn Fn(i64, &str, &str, i64) -> Vec<CallTarget>,
    ) -> Result<(Vec<CallTreeEdge>, bool)> {
        use std::collections::{HashMap, HashSet};
        type Node = (String, Option<i64>);
        // Вниз с вызовом хранится и вызывающая, как она объявлена: по ней ищется адрес.
        // Число — какой по счёту из адресов вызова.
        type Written = Option<(String, String, usize)>;
        type Row = (String, String, i64, i64, Written, Option<i64>);
        let depth = max_depth.clamp(1, 10);
        let cap = max_nodes.clamp(1, CALL_TREE_MAX_EDGES);
        let mut frontier: Vec<Node> = vec![(root.to_string(), None)];
        let mut visited: HashSet<Node> = HashSet::new();
        let mut file_ids: HashMap<String, Option<i64>> = HashMap::new();
        let mut edges: Vec<CallTreeEdge> = Vec::new();
        for d in 1..=depth {
            // Рёбра уровня: (caller, callee, line, файл вызова, вниз — вызов как
            // записан, вверх — файл определения). Адрес определения ищется после
            // отсечки по `max_nodes`: у частого имени вызовов десятки тысяч.
            let mut level: Vec<Row> = Vec::new();
            for (node, file) in &frontier {
                if down {
                    let calls = match file {
                        Some(file) => self.calls_in_file(*file, "caller", node)?,
                        None => self.get_callees(node, None)?,
                    };
                    for cr in calls {
                        let line = cr.line as i64;
                        let bound = if cr.callee.contains('.') {
                            bind(cr.file_id, &cr.caller, &cr.callee, line)
                        } else {
                            Vec::new()
                        };
                        // У частого корня вызовов десятки тысяч: лишних копий не делаем.
                        if bound.len() > 1 {
                            for (n, (shown, _)) in bound.into_iter().enumerate() {
                                let written = Some((cr.caller.clone(), cr.callee.clone(), n));
                                level.push((node.clone(), shown, line, cr.file_id, written, None));
                            }
                            continue;
                        }
                        let shown = bound.into_iter().next();
                        let shown = shown.map_or_else(|| cr.callee.clone(), |(name, _)| name);
                        let written = Some((cr.caller, cr.callee, 0));
                        level.push((node.clone(), shown, line, cr.file_id, written, None));
                    }
                } else {
                    let mut callers = match file {
                        Some(_) => Vec::new(),
                        None => self.get_callers(node, None)?,
                    };
                    let mut seen_ids: HashSet<i64> = callers.iter().filter_map(|c| c.id).collect();
                    for c in callers_of(node, *file) {
                        if c.id.is_none_or(|id| seen_ids.insert(id)) {
                            callers.push(c);
                        }
                    }
                    for cr in callers {
                        let line = cr.line as i64;
                        // Определений корня бывает несколько: какое вызвано, скажет
                        // адрес вызова.
                        let written = (file.is_none()).then(|| (cr.caller.clone(), cr.callee, 0));
                        level.push((cr.caller, node.clone(), line, cr.file_id, written, *file));
                    }
                }
            }
            level.sort_unstable();
            // Вверх два написания одного вызова в строке — одно ребро.
            level.dedup_by(|a, b| {
                (&a.0, &a.1, a.2, a.3, a.5) == (&b.0, &b.1, b.2, b.3, b.5) && (!down || a.4 == b.4)
            });
            // Рёбер больше, чем разрешено, — дальше обход не продолжаем.
            let room = cap as usize - edges.len();
            let truncated = level.len() > room;
            level.truncate(room);
            frontier.clear();
            for (caller, mut callee, line, file_id, written, mut def) in level {
                let path = self.get_path_by_file_id(file_id).ok().flatten();
                let mut file_of = |target: String| {
                    *file_ids
                        .entry(target)
                        .or_insert_with_key(|p| self.get_file_id_by_path(p).ok().flatten())
                };
                let next = if !down {
                    if let Some((declared, written, _)) = written {
                        let named = callee.to_lowercase();
                        def = bind(file_id, &declared, &written, line)
                            .into_iter()
                            .find(|(name, _)| name.to_lowercase() == named)
                            .and_then(|(_, target)| file_of(target));
                    }
                    Some((caller.clone(), Some(file_id)))
                } else if let Some((declared, written, n)) = written {
                    let bound = bind(file_id, &declared, &written, line).into_iter().nth(n);
                    if let Some((name, target)) = bound {
                        callee = name;
                        def = file_of(target);
                    } else if !self.functions_in_file(file_id, &callee)?.is_empty() {
                        def = Some(file_id);
                    }
                    def.map(|def| (callee.clone(), Some(def)))
                } else {
                    None
                };
                let callee_path = def
                    .filter(|def| *def != file_id)
                    .and_then(|def| self.get_path_by_file_id(def).ok().flatten());
                edges.push(CallTreeEdge {
                    caller,
                    callee,
                    line,
                    depth: d,
                    path,
                    callee_path,
                });
                // Дальше идём только по ещё не посещённым процедурам (циклы не
                // разворачиваем). Корень уже раскрыт по всем своим определениям.
                frontier.extend(next.filter(|n| n.0 != root && visited.insert(n.clone())));
            }
            if truncated {
                return Ok((edges, true));
            }
        }
        Ok((edges, false))
    }

    /// Вызовы файла `file_id`, где `column` (`caller` или `callee`) равна `name`.
    pub fn calls_in_file(&self, file_id: i64, column: &str, name: &str) -> Result<Vec<CallRecord>> {
        let filter = self.name_in_file_filter("calls", column, name)?;
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT id, file_id, caller, callee, line FROM calls WHERE {filter} ORDER BY id"
        ))?;
        let rows = stmt.query_map(params![file_id, name], |r| {
            Ok(CallRecord {
                id: Some(r.get(0)?),
                file_id: r.get(1)?,
                caller: r.get(2)?,
                callee: r.get(3)?,
                line: r.get::<_, i64>(4)? as usize,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `id` функций с этим именем, определённых в файле.
    pub fn functions_in_file(&self, file_id: i64, name: &str) -> Result<Vec<i64>> {
        let filter = self.name_in_file_filter("functions", "name", name)?;
        let mut stmt = self
            .conn
            .prepare_cached(&format!("SELECT id FROM functions WHERE {filter}"))?;
        let rows = stmt.query_map(params![file_id, name], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Условие «имя в файле» с выбором индекса: редкое имя ищется по имени, а
    /// частое (`ПриСозданииНаСервере` — тысячи строк) — по файлу. Планировщик всегда
    /// берёт имя; по файлу всегда — дорого у модулей с десятками тысяч вызовов.
    fn name_in_file_filter(&self, table: &str, column: &str, name: &str) -> Result<String> {
        let frequent = self
            .conn
            .prepare_cached(&format!(
                "SELECT 1 FROM {table} WHERE {column} = ?1 LIMIT 1 OFFSET 500"
            ))?
            .exists(params![name])?;
        Ok(if frequent {
            format!("file_id = ?1 AND +{column} = ?2")
        } else {
            format!("+file_id = ?1 AND {column} = ?2")
        })
    }

    /// Сколько функций носят имя и где определены первые `limit`. Без чтения тел —
    /// для пометок о неоднозначности.
    pub fn definition_places(
        &self,
        name: &str,
        limit: usize,
    ) -> Result<(usize, Vec<DefinitionPlace>)> {
        let (mut total, mut places) = self.definition_places_exact(name, limit)?;
        let mut names = vec![name.to_string()];
        // Встроенный язык 1С регистр не различает: другие написания — то же имя,
        // но только в файлах BSL.
        for spelling in bsl_spellings(&self.conn, "function", name)? {
            if spelling == name {
                continue;
            }
            let mut stmt = self.conn.prepare_cached(
                "SELECT p.file_id, p.line_start, p.qualified_name FROM functions p \
                 JOIN files f ON f.id = p.file_id \
                 WHERE p.name = ?1 AND f.language = 'bsl'",
            )?;
            let mut rows = stmt.query([&spelling])?;
            while let Some(r) = rows.next()? {
                total += 1;
                if places.len() < limit {
                    places.push((r.get(0)?, r.get(1)?, r.get(2)?));
                }
            }
            names.push(spelling);
        }
        // Показаны не все — значит, какие именно, решает путь, а не история индекса.
        if total > 1 && limit > 1 {
            let by_name = "SELECT p.file_id, p.line_start, p.qualified_name FROM json_each(?2) n \
                 CROSS JOIN functions p ON p.name = n.value \
                 CROSS JOIN files f ON f.id = p.file_id \
                 WHERE p.name = ?1 OR f.language = 'bsl' \
                 ORDER BY f.path, p.line_start, p.id LIMIT ?3";
            // Имя события носят тысячи процедур: первые по пути быстрее найти, идя по индексу
            // пути, чем собрать и упорядочить все (ut, 6280 определений: 0,4 мс против 22).
            let by_path = "SELECT p.file_id, p.line_start, p.qualified_name \
                 FROM files f INDEXED BY sqlite_autoindex_files_1 \
                 CROSS JOIN functions p ON p.file_id = f.id \
                 WHERE +p.name IN (SELECT value FROM json_each(?2)) \
                   AND (+p.name = ?1 OR f.language = 'bsl') \
                 ORDER BY f.path, p.line_start, p.id LIMIT ?3";
            let fast = (total > MANY_DEFINITIONS)
                .then(|| self.conn.prepare_cached(by_path).ok())
                .flatten();
            let mut stmt = match fast {
                Some(stmt) => stmt,
                None => self.conn.prepare_cached(by_name)?,
            };
            let names = serde_json::to_string(&names)?;
            let ordered: Vec<DefinitionPlace> = stmt
                .query_map(params![name, names, limit as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            // Имя в другой форме Юникода этот запрос не находит: остаётся найденное выше.
            if ordered.len() == places.len() {
                places = ordered;
            }
        }
        Ok((total, places))
    }

    fn definition_places_exact(
        &self,
        name: &str,
        limit: usize,
    ) -> Result<(usize, Vec<DefinitionPlace>)> {
        let normalized: String = name.nfc().collect();
        for (condition, name) in [
            ("name = ?1", name),
            ("unicode_nfc(name) = ?1", normalized.as_str()),
        ] {
            let total: i64 = self.conn.query_row(
                &format!("SELECT COUNT(*) FROM functions WHERE {condition}"),
                params![name],
                |r| r.get(0),
            )?;
            if total > 0 {
                let mut stmt = self.conn.prepare_cached(&format!(
                    "SELECT file_id, line_start, qualified_name FROM functions \
                     WHERE {condition} LIMIT ?2"
                ))?;
                let rows = stmt.query_map(params![name, limit as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
                return Ok((total as usize, rows.collect::<rusqlite::Result<_>>()?));
            }
        }
        Ok((0, Vec::new()))
    }

    /// Объединённый поиск символа по имени (функции + классы + переменные + импорты)
    pub fn find_symbol(&self, name: &str, language: Option<&str>) -> Result<SymbolSearchResult> {
        // Функции
        let functions = {
            match language {
                Some(lang) => {
                    let mut stmt = self.conn.prepare(&format!(
                        "SELECT {}
                         FROM functions f JOIN files fi ON fi.id = f.file_id
                         WHERE (f.name = ?1 OR f.qualified_name = ?1) AND fi.language = ?2
                         ORDER BY f.id",
                        function_columns("f.")
                    ))?;
                    let rows = stmt.query_map(params![name, lang], row_to_function)?;
                    rows.map(|r| r.map_err(Into::into))
                        .collect::<Result<Vec<_>>>()?
                }
                None => {
                    let mut stmt = self.conn.prepare(&format!(
                        "SELECT {} FROM functions WHERE name = ?1 OR qualified_name = ?1 ORDER BY id",
                        function_columns("")
                    ))?;
                    let rows = stmt.query_map(params![name], row_to_function)?;
                    rows.map(|r| r.map_err(Into::into))
                        .collect::<Result<Vec<_>>>()?
                }
            }
        };
        // Классы
        let classes = {
            match language {
                Some(lang) => {
                    let mut stmt = self.conn.prepare(
                        "SELECT c.id, c.file_id, c.name, c.line_start, c.line_end,
                                c.bases, c.docstring, c.body, c.node_hash
                         FROM classes c JOIN files fi ON fi.id = c.file_id
                         WHERE c.name = ?1 AND fi.language = ?2 ORDER BY c.id",
                    )?;
                    let rows = stmt.query_map(params![name, lang], row_to_class)?;
                    rows.map(|r| r.map_err(Into::into))
                        .collect::<Result<Vec<_>>>()?
                }
                None => {
                    let mut stmt = self.conn.prepare(
                        "SELECT id, file_id, name, line_start, line_end,
                                bases, docstring, body, node_hash
                         FROM classes WHERE name = ?1 ORDER BY id",
                    )?;
                    let rows = stmt.query_map(params![name], row_to_class)?;
                    rows.map(|r| r.map_err(Into::into))
                        .collect::<Result<Vec<_>>>()?
                }
            }
        };
        // Язык переменной берётся из файла, как в ограниченном поиске.
        let variables = {
            let mut stmt = self.conn.prepare(
                "SELECT v.id, v.file_id, v.name, v.value, v.line FROM variables v
                 JOIN files fi ON fi.id = v.file_id
                 WHERE v.name = ?1 AND (?2 IS NULL OR fi.language = ?2) ORDER BY v.id",
            )?;
            let rows = stmt.query_map(params![name, language], row_to_variable)?;
            rows.map(|r| r.map_err(Into::into))
                .collect::<Result<Vec<_>>>()?
        };
        // Импорты
        let imports = {
            match language {
                Some(lang) => {
                    let mut stmt = self.conn.prepare(
                        "SELECT i.id, i.file_id, i.module, i.name, i.alias, i.line, i.kind
                         FROM imports i JOIN files fi ON fi.id = i.file_id
                         WHERE (i.name = ?1 OR i.alias = ?1) AND fi.language = ?2 ORDER BY i.id",
                    )?;
                    let rows = stmt.query_map(params![name, lang], row_to_import)?;
                    rows.map(|r| r.map_err(Into::into))
                        .collect::<Result<Vec<_>>>()?
                }
                None => {
                    let mut stmt = self.conn.prepare(
                        "SELECT id, file_id, module, name, alias, line, kind
                         FROM imports WHERE name = ?1 OR alias = ?1 ORDER BY id",
                    )?;
                    let rows = stmt.query_map(params![name], row_to_import)?;
                    rows.map(|r| r.map_err(Into::into))
                        .collect::<Result<Vec<_>>>()?
                }
            }
        };

        Ok(SymbolSearchResult {
            functions,
            classes,
            variables,
            imports,
        })
    }

    /// Ограничение применяется в SQL до извлечения локаций и тел.
    pub fn find_symbol_limited(
        &self,
        name: &str,
        language: Option<&str>,
        path_glob: Option<&str>,
        limit: usize,
    ) -> Result<SymbolSearchResult> {
        let query = |columns: &str, table: &str, condition: &str, remaining: usize| {
            let mut values: Vec<rusqlite::types::Value> = vec![
                name.to_string().into(),
                language.map_or(rusqlite::types::Value::Null, |s| s.to_string().into()),
            ];
            let mut sql = format!("SELECT {columns} FROM {table} s JOIN files fi ON fi.id=s.file_id WHERE ({condition}) AND (?2 IS NULL OR fi.language=?2)");
            if let Some(glob) = path_glob {
                let variants = expand_glob_variants(glob);
                let clauses: Vec<String> = variants
                    .into_iter()
                    .map(|g| {
                        values.push(normalize_glob(&g).into());
                        format!("unicode_nfc(fi.path) GLOB ?{}", values.len())
                    })
                    .collect();
                sql.push_str(&format!(" AND ({})", clauses.join(" OR ")));
            }
            values.push((remaining as i64).into());
            sql.push_str(&format!(" ORDER BY s.id LIMIT ?{}", values.len()));
            (sql, values)
        };
        // Тело в выдачу локаций не идёт — из базы его не читаем.
        let columns = FUNCTION_COLUMNS
            .map(|column| match column {
                "body" => "'' AS body".to_string(),
                _ => format!("s.{column}"),
            })
            .join(", ");
        let (sql, values) = query(
            &columns,
            "functions",
            "s.name=?1 OR s.qualified_name=?1",
            limit,
        );
        let functions = self
            .conn
            .prepare(&sql)?
            .query_map(rusqlite::params_from_iter(values), row_to_function)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut remaining = limit.saturating_sub(functions.len());
        let (sql, values) = query("s.id,s.file_id,s.name,s.line_start,s.line_end,s.bases,s.docstring,'' AS body,s.node_hash", "classes", "s.name=?1", remaining);
        let classes = self
            .conn
            .prepare(&sql)?
            .query_map(rusqlite::params_from_iter(values), row_to_class)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        remaining = remaining.saturating_sub(classes.len());
        let (sql, values) = query(
            "s.id,s.file_id,s.name,s.value,s.line",
            "variables",
            "s.name=?1",
            remaining,
        );
        let variables = self
            .conn
            .prepare(&sql)?
            .query_map(rusqlite::params_from_iter(values), row_to_variable)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        remaining = remaining.saturating_sub(variables.len());
        let (sql, values) = query(
            "s.id,s.file_id,s.module,s.name,s.alias,s.line,s.kind",
            "imports",
            "s.name=?1 OR s.alias=?1",
            remaining,
        );
        let imports = self
            .conn
            .prepare(&sql)?
            .query_map(rusqlite::params_from_iter(values), row_to_import)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(SymbolSearchResult {
            functions,
            classes,
            variables,
            imports,
        })
    }

    /// Получить все импорты файла
    pub fn get_imports_by_file(&self, file_id: i64) -> Result<Vec<ImportRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, file_id, module, name, alias, line, kind
             FROM imports WHERE file_id = ?1 ORDER BY line, id",
        )?;
        let rows = stmt.query_map(params![file_id], row_to_import)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Найти все импорты указанного модуля. Кроме точного `module` подходит имя, как оно
    /// написано в коде: в Go, Java и Rust последняя часть пути хранится отдельно в `name`,
    /// а в C и C++ имя хранится вместе со скобками или кавычками.
    pub fn get_imports_by_module(
        &self,
        module: &str,
        language: Option<&str>,
    ) -> Result<Vec<ImportRecord>> {
        let split = |sep: &str| module.rsplit_once(sep).unwrap_or(("", ""));
        let (go, java, rust) = (split("/"), split("."), split("::"));
        let mut stmt = self.conn.prepare_cached(
            "SELECT i.id, i.file_id, i.module, i.name, i.alias, i.line, i.kind
             FROM imports i JOIN files f ON f.id = i.file_id
             WHERE (?2 IS NULL OR f.language = ?2) AND i.id IN (
                 SELECT id FROM imports WHERE module = ?1
                 UNION SELECT s.id FROM imports s JOIN files fs ON fs.id = s.file_id
                     WHERE s.module IN ('<' || ?1 || '>', '\"' || ?1 || '\"')
                       AND fs.language IN ('c', 'cpp')
                 UNION SELECT s.id FROM imports s JOIN files fs ON fs.id = s.file_id
                     WHERE s.module IS NULL AND s.name = ?1
                       AND fs.language IN ('go', 'java', 'rust')
                 UNION SELECT s.id FROM imports s JOIN files fs ON fs.id = s.file_id
                     WHERE s.module = ?3 AND s.name = ?4 AND fs.language = 'go'
                 UNION SELECT s.id FROM imports s JOIN files fs ON fs.id = s.file_id
                     WHERE s.module = ?5 AND s.name = ?6 AND fs.language = 'java'
                 UNION SELECT s.id FROM imports s JOIN files fs ON fs.id = s.file_id
                     WHERE s.module = ?7 AND s.name = ?8 AND fs.language = 'rust')
             ORDER BY i.id",
        )?;
        let rows = stmt.query_map(
            params![module, language, go.0, go.1, java.0, java.1, rust.0, rust.1],
            row_to_import,
        )?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Сводная информация о файле по пути
    pub fn get_file_summary(&self, path: &str) -> Result<Option<FileSummary>> {
        let Some(path) = self.resolve_user_path(path)? else {
            return Ok(None);
        };
        let file = match self.get_file_by_path(&path)? {
            Some(f) => f,
            None => return Ok(None),
        };
        let file_id = file.id.unwrap();

        // Функции файла
        let functions = {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT {} FROM functions WHERE file_id = ?1 ORDER BY line_start",
                function_columns("")
            ))?;
            let rows = stmt.query_map(params![file_id], row_to_function)?;
            rows.map(|r| r.map_err(Into::into))
                .collect::<Result<Vec<_>>>()?
        };
        // Классы файла
        let classes = {
            let mut stmt = self.conn.prepare(
                "SELECT id, file_id, name, line_start, line_end,
                        bases, docstring, body, node_hash
                 FROM classes WHERE file_id = ?1 ORDER BY line_start",
            )?;
            let rows = stmt.query_map(params![file_id], row_to_class)?;
            rows.map(|r| r.map_err(Into::into))
                .collect::<Result<Vec<_>>>()?
        };
        // Импорты файла
        let imports = self.get_imports_by_file(file_id)?;
        // Переменные файла
        let variables = {
            let mut stmt = self.conn.prepare(
                "SELECT id, file_id, name, value, line
                 FROM variables WHERE file_id = ?1 ORDER BY line",
            )?;
            let rows = stmt.query_map(params![file_id], row_to_variable)?;
            rows.map(|r| r.map_err(Into::into))
                .collect::<Result<Vec<_>>>()?
        };

        Ok(Some(FileSummary {
            file,
            functions,
            classes,
            imports,
            variables,
        }))
    }

    /// Статистика базы данных
    pub fn get_stats(&self) -> Result<DbStats> {
        let count = |table: &str| -> Result<usize> {
            let n: i64 =
                self.conn
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                        row.get(0)
                    })?;
            Ok(n as usize)
        };
        Ok(DbStats {
            total_files: count("files")?,
            total_functions: count("functions")?,
            total_classes: count("classes")?,
            total_imports: count("imports")?,
            total_calls: count("calls")?,
            total_variables: count("variables")?,
            total_text_files: count("text_contents")?,
            // База прежней версии таблицы не имеет, а сервер чтения её не создаёт.
            files_not_utf8: count("file_marks WHERE lossy = 1").unwrap_or(0),
            indexing_status: None,
        })
    }

    // ── Phase 1: file listing, stat, read, grep_text ────────────────────────
    //
    // Новые read-only инструменты, добавленные в v0.7.0. Все работают только
    // с тем, что уже есть в индексе:
    //   * `stat_file` / `list_files`        — таблица `files`.
    //   * `read_file_text` / `grep_text`    — таблица `text_files` (FTS-индексируемые
    //                                          расширения: yaml, md, json, toml, xml,
    //                                          shell-скрипты и т.д.).
    //
    // Чтение содержимого code-файлов (.py/.bsl/.rs/...) откладывается до Phase 2
    // (миграция v4 с таблицей `file_contents`).

    /// stat_file: метаданные одного файла из таблицы `files`.
    /// Возвращает `exists=false` если файл не индексирован.
    pub fn stat_file_meta(&self, path: &str) -> Result<StatFileResult> {
        let resolved = self.resolve_user_path(path)?;
        let path = resolved.as_deref().unwrap_or(path);
        let row: Option<StatFileRow> = self
            .conn
            .query_row(
                "SELECT language, content_hash, lines_total, indexed_at, mtime, file_size, path
                 FROM files WHERE path = ?1",
                params![path],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,      // language
                        r.get::<_, String>(1)?,      // content_hash
                        r.get::<_, i64>(2)?,         // lines_total
                        r.get::<_, String>(3)?,      // indexed_at
                        r.get::<_, Option<i64>>(4)?, // mtime
                        r.get::<_, Option<i64>>(5)?, // file_size
                        r.get::<_, String>(6)?,      // path
                    ))
                },
            )
            .optional()
            .context("stat_file_meta: ошибка SELECT files")?;

        match row {
            None => Ok(StatFileResult {
                exists: false,
                path: path.to_string(),
                language: None,
                size: None,
                mtime: None,
                lines_total: None,
                content_hash: None,
                indexed_at: None,
                category: None,
                oversize: None,
                hint: Some(
                    "Файл не в индексе по этому пути. Путь — относительный от корня репо. \
                     Найдите точный путь: list_files(pattern=\"**/<имя>*\") или \
                     get_file_summary; по содержимому — grep_code(regex=…)."
                        .to_string(),
                ),
            }),
            Some((language, hash, lines_total, indexed_at, mtime, size, path_db)) => {
                // Категория: text — content есть в text_files, code — content в file_contents
                // (Phase 2). Для code дополнительно вытаскиваем oversize-флаг из file_contents.
                let has_text: i64 = self
                    .conn
                    .query_row(
                        "SELECT COUNT(*) FROM text_contents tc
                         JOIN files fi ON fi.id = tc.file_id
                         WHERE fi.path = ?1",
                        params![path_db],
                        |r| r.get(0),
                    )
                    .context("stat_file_meta: проверка text_contents")?;
                let category = if has_text > 0 { "text" } else { "code" };

                // oversize актуален только для code-файлов (для text всегда None).
                let oversize_opt = if category == "code" {
                    let oversize_int: Option<i64> = self
                        .conn
                        .query_row(
                            "SELECT oversize FROM file_contents fc
                             JOIN files fi ON fi.id = fc.file_id
                             WHERE fi.path = ?1",
                            params![path_db],
                            |r| r.get::<_, i64>(0),
                        )
                        .optional()
                        .context("stat_file_meta: проверка file_contents")?;
                    oversize_int.map(|i| i != 0)
                } else {
                    None
                };

                Ok(StatFileResult {
                    exists: true,
                    path: path_db,
                    language: Some(language),
                    size,
                    mtime,
                    lines_total: Some(lines_total as usize),
                    content_hash: Some(hash),
                    indexed_at: Some(indexed_at),
                    category: Some(category.to_string()),
                    oversize: oversize_opt,
                    hint: None,
                })
            }
        }
    }

    /// Условия отбора файлов — общий код для выборки (`list_files_filtered`) и
    /// для подсчёта общего числа (`count_files_filtered`). Вынесено, чтобы
    /// фильтры двух запросов не разъехались: иначе счётчик в ответе начнёт
    /// врать сильнее, чем его отсутствие (M-12).
    fn files_filter_clause(
        pattern: Option<&str>,
        path_prefix: Option<&str>,
        language: Option<&str>,
    ) -> (String, Vec<Box<dyn rusqlite::ToSql>>) {
        let mut conds: Vec<String> = Vec::new();
        let mut params_dyn: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(g) = pattern {
            // W12-mini: brace-альтернативы `{a,b}` → OR-группа GLOB-условий.
            let variants = expand_glob_variants(g);
            conds.push(format!(
                "({})",
                vec!["unicode_nfc(path) GLOB ?"; variants.len()].join(" OR ")
            ));
            for v in variants {
                params_dyn.push(Box::new(normalize_glob(&v)));
            }
        }
        if let Some(p) = path_prefix {
            // Экранируем спецсимволы LIKE (%, _) — пользователь может передать
            // `path/with_underscore`. Обязательна оговорка ESCAPE: без неё SQLite
            // считает обратный слэш обычным символом и ищет путь, в котором он
            // буквально стоит, — совпадений не бывает никогда, отказ молчаливый
            // (H-5). До правки экранирование не помогало, а само создавало дефект.
            conds.push("unicode_nfc(path) LIKE ? ESCAPE '\\'".to_string());
            let normalized: String = strip_current_dir(p).nfc().collect();
            let escaped = normalized
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            params_dyn.push(Box::new(format!("{}%", escaped)));
        }
        if let Some(l) = language {
            conds.push("language = ?".to_string());
            params_dyn.push(Box::new(l.to_string()));
        }
        let where_clause = if conds.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conds.join(" AND "))
        };
        (where_clause, params_dyn)
    }

    /// Есть ли в индексе хотя бы один файл, в том числе текстовый или oversize.
    pub fn has_indexed_files(&self) -> Result<bool> {
        Ok(self
            .conn
            .query_row("SELECT EXISTS(SELECT 1 FROM files)", [], |row| row.get(0))?)
    }

    /// Проверка отбора без чтения содержимого и без подсчёта всех совпадений.
    pub(crate) fn has_files_matching(
        &self,
        path_glob: Option<&str>,
        language: Option<&str>,
    ) -> Result<bool> {
        let (clause, params) = Self::files_filter_clause(path_glob, None, language);
        let sql = format!("SELECT EXISTS(SELECT 1 FROM files {clause})");
        Ok(self.conn.query_row(
            &sql,
            rusqlite::params_from_iter(params.iter().map(Box::as_ref)),
            |row| row.get(0),
        )?)
    }

    /// Сколько файлов подходит под те же фильтры, что и `list_files_filtered`,
    /// но без ограничения по числу. Нужен, чтобы выдача могла честно сказать
    /// «показано 500 из N», а не выглядеть полным перечнем каталога (M-12).
    /// Вызывается только когда выборка упёрлась в свой потолок — на обычных
    /// запросах лишнего прохода по таблице нет.
    pub fn count_files_filtered(
        &self,
        pattern: Option<&str>,
        path_prefix: Option<&str>,
        language: Option<&str>,
    ) -> Result<usize> {
        let (where_clause, params_dyn) = Self::files_filter_clause(pattern, path_prefix, language);
        let sql = format!("SELECT COUNT(*) FROM files {}", where_clause);
        let params_refs: Vec<&dyn rusqlite::ToSql> = params_dyn
            .iter()
            .map(|b| &**b as &dyn rusqlite::ToSql)
            .collect();
        let total: i64 = self
            .conn
            .query_row(&sql, params_refs.as_slice(), |row| row.get(0))?;
        Ok(total.max(0) as usize)
    }

    fn bounded_files_query(
        pattern: Option<&str>,
        path_prefix: Option<&str>,
        language: Option<&str>,
        max_files: usize,
    ) -> (String, Vec<Box<dyn rusqlite::ToSql>>) {
        let (clause, mut params) = Self::files_filter_clause(pattern, path_prefix, language);
        let predicate = clause.strip_prefix("WHERE ").unwrap_or("1");
        // Фильтр в SELECT: отвергнутые строки тоже расходуют бюджет прохода.
        let sql = format!(
            "SELECT path, language, lines_total, file_size, mtime, ({predicate})
             FROM files INDEXED BY idx_files_path ORDER BY path LIMIT ?"
        );
        params.push(Box::new(i64::try_from(max_files).unwrap_or(i64::MAX)));
        (sql, params)
    }

    pub fn list_files_filtered_budgeted(
        &self,
        pattern: Option<&str>,
        path_prefix: Option<&str>,
        language: Option<&str>,
        limit: usize,
        budget: search_support::SearchBudget,
    ) -> Result<BoundedFileList> {
        use search_support::{deadline_expired, SearchStop, SearchUsage};
        let mut result = BoundedFileList {
            files: Vec::new(),
            usage: SearchUsage::default(),
            complete: false,
        };
        let stop = if deadline_expired() {
            Some(SearchStop::Cancelled)
        } else if budget.max_files == 0 {
            Some(SearchStop::Files)
        } else if limit == 0 || budget.max_matches == 0 {
            Some(SearchStop::Matches)
        } else {
            None
        };
        if let Some(stop) = stop {
            result.usage.stopped = Some(stop);
            return Ok(result);
        }
        let (sql, params) =
            Self::bounded_files_query(pattern, path_prefix, language, budget.max_files);
        let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| &**p).collect();
        let mut stmt = self.conn.prepare(&sql)?;
        if deadline_expired() {
            result.usage.stopped = Some(SearchStop::Cancelled);
            return Ok(result);
        }
        let mut rows = stmt.query(refs.as_slice())?;
        loop {
            if deadline_expired() {
                result.usage.stopped = Some(SearchStop::Cancelled);
                break;
            }
            if result.usage.files >= budget.max_files {
                result.usage.stopped = Some(SearchStop::Files);
                break;
            }
            let row = rows.next()?;
            if row.is_some() {
                result.usage.files += 1;
            }
            if deadline_expired() {
                result.usage.stopped = Some(SearchStop::Cancelled);
                break;
            }
            let Some(row) = row else {
                result.complete = true;
                break;
            };
            if row.get::<_, bool>(5)? {
                let file = ListedFile {
                    path: row.get(0)?,
                    language: row.get(1)?,
                    lines_total: row.get::<_, i64>(2)? as usize,
                    size: row.get(3)?,
                    mtime: row.get(4)?,
                };
                result.usage.dependent_files.push(file.path.clone());
                result.files.push(file);
                result.usage.matches += 1;
                if result.files.len() >= limit.min(budget.max_matches) {
                    result.usage.stopped = Some(SearchStop::Matches);
                    break;
                }
            }
        }
        Ok(result)
    }

    /// list_files: список файлов с опциональными фильтрами (glob по пути,
    /// префикс пути, язык). Возвращает `Vec<ListedFile>` с метаданными.
    ///
    /// `pattern` использует SQLite GLOB (`*` матчит любой символ, включая `/`,
    /// поэтому `*.py` рекурсивно). `**` нормализуется в `*` для совместимости
    /// с привычным glob-синтаксисом.
    pub fn list_files_filtered(
        &self,
        pattern: Option<&str>,
        path_prefix: Option<&str>,
        language: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ListedFile>> {
        let (where_clause, mut params_dyn) =
            Self::files_filter_clause(pattern, path_prefix, language);
        let sql = format!(
            "SELECT path, language, lines_total, file_size, mtime
             FROM files {} ORDER BY path LIMIT ? OFFSET ?",
            where_clause
        );
        params_dyn.push(Box::new(sql_int(limit)));
        params_dyn.push(Box::new(sql_int(offset)));
        let params_refs: Vec<&dyn rusqlite::ToSql> = params_dyn
            .iter()
            .map(|b| &**b as &dyn rusqlite::ToSql)
            .collect();

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_refs.as_slice(), |row| {
            Ok(ListedFile {
                path: row.get::<_, String>(0)?,
                language: row.get::<_, String>(1)?,
                lines_total: row.get::<_, i64>(2)? as usize,
                size: row.get::<_, Option<i64>>(3)?,
                mtime: row.get::<_, Option<i64>>(4)?,
            })
        })?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// read_file_text: прочитать содержимое text-файла.
    /// Для code-файлов (Phase 1) — content в БД нет, возвращается результат
    /// с `category="code"` и пустой строкой; вызывающая сторона должна
    /// сообщить пользователю, что для code-файлов нужно дождаться Phase 2.
    ///
    /// `line_start`/`line_end` — 1-based, оба inclusive. Если оба None —
    /// возвращается весь файл (с применением soft-cap).
    pub fn read_file_text(
        &self,
        path: &str,
        options: ReadFileOptions,
    ) -> Result<Option<ReadFileResult>> {
        let Some(path) = self.resolve_user_path(path)? else {
            return Ok(None);
        };
        let ReadFileOptions {
            line_start,
            line_end,
            soft_cap_lines,
            soft_cap_bytes,
            hard_cap_bytes,
            // Эффективный лимит размера code-файла для этого репо.
            size_limit_bytes,
        } = options;
        // Сначала ищем файл в files (берём id, lines_total, indexed_at, file_size, mtime)
        // Тип строки метаданных файла: id, lines_total, indexed_at, file_size, mtime.
        type FileMetaRow = (i64, i64, String, Option<i64>, Option<i64>);
        let meta: Option<FileMetaRow> = self
            .conn
            .query_row(
                "SELECT id, lines_total, indexed_at, file_size, mtime FROM files WHERE path = ?1",
                params![path],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                    ))
                },
            )
            .optional()
            .context("read_file_text: ошибка SELECT files")?;

        let Some((file_id, lines_total_i, indexed_at, file_size, mtime)) = meta else {
            return Ok(None);
        };
        let lines_total = lines_total_i as usize;

        // Содержимое text-файла (yaml/md/xml/sh и т.п.) хранится СЖАТО (zstd)
        // в text_contents — разжимаем в Rust.
        let content_opt: Option<String> = self
            .read_text_content(file_id)
            .context("read_file_text: чтение text_contents")?;

        if let Some(content) = content_opt {
            let (sliced, lines_returned, truncated) = slice_with_caps(
                &content,
                line_start,
                line_end,
                soft_cap_lines,
                soft_cap_bytes,
                hard_cap_bytes,
            )?;
            return Ok(Some(ReadFileResult {
                hint: cut_line_hint(&content, line_start, &sliced, truncated),
                content: sliced,
                lines_returned,
                lines_total,
                truncated,
                indexed_at,
                category: "text".to_string(),
                oversize: false,
                file_size,
                mtime,
                size_limit: None,
            }));
        }

        // Code-файл (Phase 2): пробуем `file_contents`. Три ветки:
        //   1. Нет записи           → переходное состояние, backfill ещё не дошёл.
        //   2. Запись oversize=1    → файл крупнее лимита, content не сохранён.
        //   3. Запись с blob        → decode zstd, slice, отдать.
        let fc_row = self.read_file_content(file_id)?;
        match fc_row {
            None => {
                // Переходное состояние — пустой content + hint, что backfill ещё в работе.
                Ok(Some(ReadFileResult {
                    content: String::new(),
                    lines_returned: 0,
                    lines_total,
                    truncated: false,
                    indexed_at,
                    category: "code".to_string(),
                    oversize: false,
                    file_size,
                    mtime,
                    size_limit: None,
                    hint: Some(
                        "Content code-файла ещё не наполнен (backfill в процессе после v0.8.0). \
                         Перезапустите запрос через несколько секунд или используйте \
                         get_function/get_class/grep_body для целевого чтения."
                            .to_string(),
                    ),
                }))
            }
            Some((None, true)) => {
                // Файл крупнее лимита — намеренно без content.
                let hint = match (file_size, size_limit_bytes) {
                    (Some(fs), Some(lim)) => format!(
                        "Файл превышает лимит сохранения content ({} байт > {} байт). \
                         Используйте get_function/get_class/grep_body для целевого чтения, \
                         либо увеличьте `[indexer].max_code_file_size_bytes` или \
                         `[[paths]].max_code_file_size_bytes` в daemon.toml.",
                        fs, lim
                    ),
                    _ => "Файл oversize: content не сохранён в индексе. \
                          Используйте get_function/get_class/grep_body."
                        .to_string(),
                };
                Ok(Some(ReadFileResult {
                    content: String::new(),
                    lines_returned: 0,
                    lines_total,
                    truncated: false,
                    indexed_at,
                    category: "code".to_string(),
                    oversize: true,
                    file_size,
                    mtime,
                    size_limit: size_limit_bytes,
                    hint: Some(hint),
                }))
            }
            Some((Some(content), _)) => {
                // Нормальный case: разжатый content code-файла.
                let (sliced, lines_returned, truncated) = slice_with_caps(
                    &content,
                    line_start,
                    line_end,
                    soft_cap_lines,
                    soft_cap_bytes,
                    hard_cap_bytes,
                )?;
                Ok(Some(ReadFileResult {
                    hint: cut_line_hint(&content, line_start, &sliced, truncated),
                    content: sliced,
                    lines_returned,
                    lines_total,
                    truncated,
                    indexed_at,
                    category: "code".to_string(),
                    oversize: false,
                    file_size,
                    mtime,
                    size_limit: None,
                }))
            }
            Some((None, false)) => {
                // Невалидное состояние: blob=NULL, oversize=0. По логике записи
                // такого быть не должно — только oversize-запись имеет blob=NULL.
                // Трактуем как переходное состояние (как будто записи нет вовсе).
                Ok(Some(ReadFileResult {
                    content: String::new(),
                    lines_returned: 0,
                    lines_total,
                    truncated: false,
                    indexed_at,
                    category: "code".to_string(),
                    oversize: false,
                    file_size,
                    mtime,
                    size_limit: None,
                    hint: Some(
                        "Битая запись file_contents (blob=NULL без oversize). \
                         Перезапустите индексацию репо."
                            .to_string(),
                    ),
                }))
            }
        }
    }

    /// grep_text: regex-поиск по содержимому text-файлов.
    /// Pre-filter через REGEXP в SQL, post-process на номера строк и контекст.
    pub fn grep_text_filtered(
        &self,
        regex_pattern: &str,
        path_glob: Option<&str>,
        language: Option<&str>,
        limit: usize,
        context_lines: usize,
        max_total_bytes: usize,
    ) -> Result<(Vec<GrepTextMatch>, bool, usize)> {
        self.grep_text_filtered_budgeted(
            regex_pattern,
            path_glob,
            language,
            limit,
            context_lines,
            max_total_bytes,
            crate::storage::search_support::SearchBudget::UNLIMITED,
            0,
        )
        .map(|(matches, truncated, unreadable, _)| (matches, truncated, unreadable))
    }

    /// grep_body с поддержкой context_lines. Существующий `grep_body` без
    /// контекста остаётся для обратной совместимости (вызовы из cli.rs/тестов).
    /// Этот метод дополнительно набирает строки контекста вокруг каждой
    /// первой партии совпадений (до 3, как у `match_lines`).
    pub fn grep_body_with_options(
        &self,
        options: GrepBodyOptions<'_>,
    ) -> Result<(Vec<GrepBodyMatch>, bool)> {
        let GrepBodyOptions {
            pattern,
            regex_pattern,
            language,
            path_glob,
            limit,
            offset,
            context_lines,
            max_total_bytes,
        } = options;
        // Оба критерия сразу: тела отбирает `pattern`, поэтому и строки ищет он.
        let regex_pattern = regex_pattern.filter(|_| pattern.is_none());
        // Базовое условие body (см. `body_substring_param` о подстроке)
        let (body_condition, body_param) = match (pattern, regex_pattern) {
            (Some(p), _) => ("body REGEXP ?".to_string(), body_substring_param(p)),
            (_, Some(r)) => ("body REGEXP ?".to_string(), r.to_string()),
            _ => anyhow::bail!("Необходимо указать pattern или regex"),
        };

        // Доп. условия для общей секции (применяются и к functions, и к classes)
        // W12-mini: brace-альтернативы `{a,b}` → OR-группа GLOB-условий.
        let glob_variants: Vec<String> = path_glob
            .map(|g| {
                expand_glob_variants(g)
                    .iter()
                    .map(|v| normalize_glob(v))
                    .collect()
            })
            .unwrap_or_default();
        let mut extra_conds: Vec<String> = Vec::new();
        if language.is_some() {
            extra_conds.push("fi.language = ?".to_string());
        }
        if !glob_variants.is_empty() {
            extra_conds.push(format!(
                "({})",
                vec!["unicode_nfc(fi.path) GLOB ?"; glob_variants.len()].join(" OR ")
            ));
        }
        let extra_clause_str = if extra_conds.is_empty() {
            String::new()
        } else {
            format!(" AND {}", extra_conds.join(" AND "))
        };

        // Параметры дублируются на functions и classes секции UNION'а.
        // Собираем сразу финальный вектор без хитрых клонов Box<dyn ToSql>.
        let lang_norm: Option<String> = language.map(|s| s.to_string());
        let mut full_params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        for _ in 0..2 {
            full_params.push(Box::new(body_param.clone()));
            if let Some(ref l) = lang_norm {
                full_params.push(Box::new(l.clone()));
            }
            for g in &glob_variants {
                full_params.push(Box::new(g.clone()));
            }
        }
        let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        full_params.push(Box::new(fetch_limit));
        full_params.push(Box::new(sql_int(offset)));

        let sql = format!(
            "SELECT fi.path, fn.name, 'function' as kind, fn.line_start, fn.line_end, fn.body
             FROM functions fn JOIN files fi ON fi.id = fn.file_id
             WHERE fn.{cond}{extra}
             UNION ALL
             SELECT fi.path, c.name, 'class' as kind, c.line_start, c.line_end, c.body
             FROM classes c JOIN files fi ON fi.id = c.file_id
             WHERE c.{cond}{extra}
             ORDER BY 1, 4, 3, 2, 5
             LIMIT ? OFFSET ?",
            cond = body_condition,
            extra = extra_clause_str
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let params_refs: Vec<&dyn rusqlite::ToSql> = full_params
            .iter()
            .map(|b| &**b as &dyn rusqlite::ToSql)
            .collect();
        let raw: Vec<(String, String, String, i64, i64, String)> = stmt
            .query_map(params_refs.as_slice(), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let compiled_re = regex_pattern
            .map(regex::Regex::new)
            .transpose()
            .context("grep_body_with_options: невалидный regex")?;

        let mut total_bytes: usize = 0;
        let mut out: Vec<GrepBodyMatch> = Vec::new();
        for (file_path, name, kind, ls, le, body) in raw.into_iter() {
            if out.len() == limit {
                return Ok((out, true));
            }
            let line_start = ls as usize;
            let line_end = le as usize;
            let body_lines: Vec<&str> = body.lines().collect();
            let mut all_matches: Vec<usize> = Vec::new(); // индексы строк в body (0-based)
            for (i, line) in body_lines.iter().enumerate() {
                let matched = if let Some(ref re) = compiled_re {
                    re.is_match(line)
                } else if let Some(p) = pattern {
                    line.to_lowercase().contains(&p.to_lowercase())
                } else {
                    false
                };
                if matched {
                    all_matches.push(i);
                }
            }
            let total = all_matches.len();
            let match_lines: Vec<usize> =
                all_matches.iter().take(3).map(|i| line_start + i).collect();
            let match_count = if total > 3 { Some(total) } else { None };
            // Контекст: первые до 3 матчей, по context_lines строк до/после;
            // строки склеиваются в общий список без дублей.
            let context = if context_lines > 0 {
                let mut included: std::collections::BTreeSet<usize> = Default::default();
                for &mi in all_matches.iter().take(3) {
                    let from = mi.saturating_sub(context_lines);
                    let to = (mi + context_lines + 1).min(body_lines.len());
                    for j in from..to {
                        included.insert(j);
                    }
                }
                included
                    .into_iter()
                    .map(|j| ContextLine {
                        line: line_start + j,
                        content: body_lines[j].to_string(),
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let row_bytes = file_path.len()
                + name.len()
                + kind.len()
                + match_lines.len() * 8
                + context.iter().map(|c| c.content.len()).sum::<usize>();
            total_bytes = total_bytes.saturating_add(row_bytes);
            if total_bytes > max_total_bytes {
                return Ok((out, true));
            }
            out.push(GrepBodyMatch {
                file_path,
                name,
                kind,
                line_start,
                line_end,
                match_lines,
                match_count,
                context,
            });
        }
        Ok((out, false))
    }

    // ── Bulk-load ────────────────────────────────────────────────────────────

    /// Инициализировать БД для массовой первичной загрузки: только таблицы, без индексов.
    ///
    /// Используется когда БД пустая и нужно загрузить большое количество файлов.
    /// Индексы и триггеры создаются позже через `finish_bulk_load`.
    pub fn initialize_for_bulk(&self) -> Result<()> {
        schema::initialize_tables_only(&self.conn)
            .context("initialize_for_bulk: ошибка создания таблиц без индексов")?;
        Ok(())
    }

    /// Подготовить БД к массовой загрузке: удалить индексы и FTS-триггеры.
    ///
    /// Вызывать перед началом bulk-load, если планируется индексация > N файлов.
    /// Без индексов и триггеров каждый INSERT выполняется значительно быстрее.
    /// Снять FTS-триггеры (functions/classes), не трогая B-tree индексы.
    ///
    /// Нужно перед пакетным DELETE старых строк в bulk-обновлении непустой БД:
    /// иначе каждый удаляемый ряд построчно дёргал бы fts_*_delete-триггер.
    /// FTS всё равно перестраивается целиком в [`finish_bulk_load`].
    pub fn drop_fts_triggers(&self) -> Result<()> {
        schema::drop_fts_triggers(&self.conn)
            .context("drop_fts_triggers: ошибка удаления FTS-триггеров")?;
        Ok(())
    }

    /// Пакетно удалить строки-потомки для набора файлов (bulk-обновление
    /// непустой БД).
    ///
    /// Чистит ТОЛЬКО таблицы, вторичный индекс которых (`idx_*_file`) дропается
    /// в bulk-режиме: `functions`, `classes`, `imports`, `calls`, `variables`.
    /// Для них построчный `DELETE WHERE file_id = ?` без индекса вырождается в
    /// полный скан таблицы на каждый файл — квадратичная деградация на больших
    /// БД (на УТ: calls ~1,9 млн строк × ~15 тыс. файлов). Один проход `IN (...)`,
    /// пока индексы `idx_*_file` ещё живы, снимает проблему.
    ///
    /// Текст/FTS здесь НЕ трогаем намеренно: `text_contents` имеет `file_id`
    /// первичным ключом (удаление дёшево), а contentless-указатель
    /// `fts_text_files` идемпотентно пересобирается в [`insert_text_file`] при
    /// повторной записи файла (тот сам снимает старый токен по старому тексту).
    /// Отдельный пакетный проход по тексту не нужен и был бы неверным.
    ///
    /// Вызывать ДО [`prepare_bulk_load`] (пока индексы `idx_*_file` живы).
    /// Всё удаление — в одной транзакции. В ней же сбрасываются хеш, время и
    /// размер файлов: если процесс снимут до записи новых строк, а файл вернётся
    /// к прежнему содержимому, следующий проход обязан его прочитать (#159).
    pub fn delete_file_data_bulk(&self, file_ids: &[i64]) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        // Таблицы с дропаемым в bulk вторичным индексом по file_id и признаки
        // неполного разбора: запись полного результата в bulk их не снимает.
        const TABLES: [&str; 7] = [
            "functions",
            "classes",
            "imports",
            "calls",
            "variables",
            "file_parse_issues",
            "file_marks",
        ];
        // Чанк ≤ 900 id — с запасом под лимит переменных SQLite (999) и длину SQL.
        const CHUNK: usize = 900;

        self.begin_batch()?;
        let outcome = (|| -> Result<()> {
            for chunk in file_ids.chunks(CHUNK) {
                // file_ids получены из БД (i64) — инлайним как литералы, инъекции нет.
                let list = chunk
                    .iter()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                for table in TABLES {
                    self.conn
                        .execute(
                            &format!("DELETE FROM {table} WHERE file_id IN ({list})"),
                            [],
                        )
                        .with_context(|| format!("delete_file_data_bulk: DELETE FROM {table}"))?;
                }
                self.conn
                    .execute(
                        &format!(
                            "UPDATE files SET content_hash = '', mtime = NULL, file_size = NULL \
                             WHERE id IN ({list})"
                        ),
                        [],
                    )
                    .context("delete_file_data_bulk: сброс сведений о файлах")?;
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => {
                self.commit_batch()?;
                Ok(())
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Ключ отметки «массовая загрузка не завершена» в таблице `index_state`.
    pub const BULK_IN_PROGRESS_KEY: &'static str = schema::BULK_IN_PROGRESS_KEY;

    /// Поставить или снять отметку «массовая загрузка не завершена».
    ///
    /// Ставится перед снятием индексов, снимается после их пересоздания. Пишется
    /// отдельной транзакцией, вне батчей записи файлов: весь смысл отметки в том,
    /// чтобы пережить убийство процесса, поэтому она должна попасть на диск сразу.
    pub fn set_bulk_in_progress(&self, on: bool) -> Result<()> {
        if on {
            self.conn
                .execute(
                    "INSERT OR REPLACE INTO index_state (key, value) VALUES (?1, '1')",
                    params![Self::BULK_IN_PROGRESS_KEY],
                )
                .context("set_bulk_in_progress: не удалось поставить отметку")?;
        } else {
            self.conn
                .execute(
                    "DELETE FROM index_state WHERE key = ?1",
                    params![Self::BULK_IN_PROGRESS_KEY],
                )
                .context("set_bulk_in_progress: не удалось снять отметку")?;
        }
        Ok(())
    }

    /// Осталась ли в базе отметка о незавершённой массовой загрузке.
    ///
    /// Отсутствие таблицы (база от прежней версии) читается как «отметки нет»:
    /// такие базы собирались одним куском и либо достроены, либо пусты.
    pub fn bulk_in_progress(&self) -> bool {
        schema::bulk_load_in_progress(&self.conn)
    }

    /// Ключ отметки «слой надстройки дошёл до конца».
    pub const EXTRAS_BUILD_COMPLETE_KEY: &'static str = schema::EXTRAS_BUILD_COMPLETE_KEY;

    /// Достроена ли надстройка до конца в прошлом проходе.
    ///
    /// Отсутствие ключа — «да»: база прежней версии или репозиторий без
    /// надстройки не должны гонять полный пересбор на каждом старте. Значение
    /// `0` ставят процессоры-расширения на время своей работы; успешное
    /// завершение снова пишет `1`.
    pub fn extras_build_complete(&self) -> bool {
        !matches!(self.extras_build_complete_state(), Ok(Some(false)))
    }

    /// Прочитать отметку без подмены ошибки «да»: `Ok(None)` — ключа нет (база
    /// прежней версии или репозиторий без надстройки), `Err` — прочитать не
    /// удалось. Нужен гейту инструментов: при сбое чтения он обязан закрыться,
    /// а не открыть неполный слой.
    pub fn extras_build_complete_state(&self) -> Result<Option<bool>> {
        match self.conn.query_row(
            "SELECT value FROM index_state WHERE key = ?1",
            params![Self::EXTRAS_BUILD_COMPLETE_KEY],
            |r| r.get::<_, String>(0),
        ) {
            Ok(v) => Ok(Some(v.trim() != "0")),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e).context("extras_build_complete: не удалось прочитать отметку"),
        }
    }

    /// Поставить отметку о завершённости (или незавершённости) надстройки.
    ///
    /// Пишется отдельной транзакцией, как и [`Self::set_bulk_in_progress`]:
    /// отметка обязана пережить убийство процесса.
    pub fn set_extras_build_complete(&self, complete: bool) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO index_state (key, value) VALUES (?1, ?2)",
                params![
                    Self::EXTRAS_BUILD_COMPLETE_KEY,
                    if complete { "1" } else { "0" }
                ],
            )
            .context("set_extras_build_complete: не удалось записать отметку")?;
        Ok(())
    }

    /// Отметить, что надстройка отстала от записанных файлов (#159).
    ///
    /// Вызывать до первой записи файлов: внутри открытой транзакции отметка
    /// фиксируется вместе с ними. В репозитории без надстройки ничего не пишет:
    /// такой узнаётся по отсутствию [`Self::EXTRAS_BUILD_COMPLETE_KEY`].
    pub fn mark_extras_stale(&self) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO index_state (key, value) \
                 SELECT ?1, '1' WHERE EXISTS (SELECT 1 FROM index_state WHERE key = ?2)",
                params![schema::EXTRAS_STALE_KEY, Self::EXTRAS_BUILD_COMPLETE_KEY],
            )
            .context("mark_extras_stale: не удалось поставить отметку")?;
        Ok(())
    }

    /// Снять отметку [`Self::mark_extras_stale`]: надстройка догнала файлы.
    pub fn clear_extras_stale(&self) -> Result<()> {
        self.conn
            .execute(
                "DELETE FROM index_state WHERE key = ?1",
                params![schema::EXTRAS_STALE_KEY],
            )
            .context("clear_extras_stale: не удалось снять отметку")?;
        Ok(())
    }

    /// Осталась ли отметка об отставшей надстройке: прошлое обновление прервано
    /// или закончилось ошибкой. Какие строки надстройки успели записаться,
    /// неизвестно, поэтому догоняет её только полный пересбор.
    pub fn extras_stale(&self) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM index_state WHERE key = ?1)",
                params![schema::EXTRAS_STALE_KEY],
                |r| r.get(0),
            )
            .context("extras_stale: не удалось прочитать отметку")
    }

    /// Номер версии данных, который собирает ТЕКУЩИЙ бинарник.
    pub const INDEX_DATA_VERSION: u32 = schema::INDEX_DATA_VERSION;

    /// Ключ номера версии данных в таблице `index_state`.
    pub const DATA_VERSION_KEY: &'static str = schema::DATA_VERSION_KEY;

    /// Записать номер версии данных, которой собрана база.
    ///
    /// Отдельная транзакция вне батчей записи файлов: номер подводит итог всему
    /// проходу и должен попасть на диск вместе с ним, а не раствориться в откате
    /// последнего батча.
    pub fn set_data_version(&self, version: u32) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO index_state (key, value) VALUES (?1, ?2)",
                params![Self::DATA_VERSION_KEY, version.to_string()],
            )
            .context("set_data_version: не удалось записать номер версии данных")?;
        Ok(())
    }

    /// Номер версии данных, которым собрана база. `0` — база от прежней версии
    /// (номера в ней нет).
    pub fn data_version(&self) -> u32 {
        schema::index_data_version(&self.conn)
    }

    /// Расхождение номера в базе с номером текущего бинарника — признак того,
    /// что часть данных собрана прежней версией.
    pub fn data_version_status(&self) -> DataVersionStatus {
        let built = self.data_version();
        DataVersionStatus {
            built,
            current: Self::INDEX_DATA_VERSION,
            stale: built < Self::INDEX_DATA_VERSION,
        }
    }

    pub fn prepare_bulk_load(&self) -> Result<()> {
        schema::drop_indexes_and_triggers(&self.conn)
            .context("prepare_bulk_load: ошибка удаления индексов и триггеров")?;
        Ok(())
    }

    /// Завершить массовую загрузку: пересоздать индексы, триггеры и перестроить FTS.
    ///
    /// Вызывать после завершения bulk-load. Пересоздание индексов одним проходом
    /// дешевле, чем инкрементальное обновление на каждый INSERT.
    pub fn finish_bulk_load(&self) -> Result<()> {
        // Отложенная сборка (`defer_fts`): FTS не перестраиваем сейчас, только
        // триггеры и индексы. Поиск закрыт флагом `fts_build_pending` до
        // `build_fts_deferred`.
        let skip_fts = self.fts_build_pending();
        schema::rebuild_indexes_and_triggers(&self.conn, skip_fts)
            .context("finish_bulk_load: ошибка пересоздания индексов и триггеров")?;
        Ok(())
    }

    /// Ключ отметки «полнотекстовый поиск ещё не собран».
    pub const FTS_BUILD_PENDING_KEY: &'static str = schema::FTS_BUILD_PENDING_KEY;

    /// Идёт ли отложенная сборка полнотекста: пока да, `search_*` закрыты.
    ///
    /// Отсутствие ключа/таблицы читается как «собран» — базы прежних версий не
    /// должны закрывать поиск.
    pub fn fts_build_pending(&self) -> bool {
        self.conn
            .query_row(
                "SELECT value FROM index_state WHERE key = ?1",
                params![Self::FTS_BUILD_PENDING_KEY],
                |r| r.get::<_, String>(0),
            )
            .map(|v| v.trim() == "1")
            .unwrap_or(false)
    }

    /// Поставить/снять отметку «полнотекст ещё не собран». Отдельная
    /// транзакция: отметка должна пережить убийство процесса, иначе поиск
    /// откроется на несобранном FTS.
    pub fn set_fts_build_pending(&self, on: bool) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO index_state (key, value) VALUES (?1, ?2)",
                params![Self::FTS_BUILD_PENDING_KEY, if on { "1" } else { "0" }],
            )
            .context("set_fts_build_pending: не удалось записать отметку")?;
        Ok(())
    }

    /// Собрать отложенный полнотекст: `fts_functions`, `fts_classes` и (заново)
    /// `fts_text_files` из `text_contents`. Снимает флаг `fts_build_pending`.
    ///
    /// Вызывается вызывающим ПОСЛЕ объявления папки готовой (ранняя готовность):
    /// пока функция не вернулась, `search_*` закрыты флагом. `fts_text_files`
    /// пересобирается с нуля — при отложенной загрузке токены текстовых файлов
    /// не писались вовсе, а старые (при обновлении существующей базы) подлежат
    /// замене.
    pub fn build_fts_deferred(&self) -> Result<()> {
        // 1. Функции и классы: источники — основные таблицы, одна команда rebuild.
        let t = std::time::Instant::now();
        self.conn
            .execute_batch("INSERT INTO fts_functions(fts_functions) VALUES('rebuild');")
            .context("build_fts_deferred: rebuild fts_functions")?;
        tracing::debug!(
            "отложенный FTS: функции перестроены за {} мс",
            t.elapsed().as_millis()
        );
        let t = std::time::Instant::now();
        self.conn
            .execute_batch("INSERT INTO fts_classes(fts_classes) VALUES('rebuild');")
            .context("build_fts_deferred: rebuild fts_classes")?;
        tracing::debug!(
            "отложенный FTS: классы перестроены за {} мс",
            t.elapsed().as_millis()
        );

        // 2. Текст: чистый contentless-указатель + проход по сжатым содержимым.
        // DROP+CREATE одной транзакцией: читатели видят либо старую таблицу,
        // либо новую, но не «пропавшую». Ошибку внутри (например, откат
        // `CREATE VIRTUAL TABLE`) снимаем сами: `execute_batch` останавливается
        // на первом сбое, оставляя транзакцию открытой.
        let t = std::time::Instant::now();
        let recreate = self.conn.execute_batch(
            "BEGIN;
             DROP TABLE IF EXISTS fts_text_files;
             CREATE VIRTUAL TABLE fts_text_files USING fts5(content, content='');
             COMMIT;",
        );
        if let Err(e) = recreate {
            if let Err(rb) = self.rollback_batch() {
                tracing::warn!("отложенный FTS: откат пересоздания не удался: {}", rb);
            }
            return Err(e).context("build_fts_deferred: пересоздание fts_text_files");
        }

        let mut scanned = 0usize;
        let mut written = 0usize;
        // Откатываем только СВОЮ транзакцию: если `begin_batch` не прошёл
        // (например, чужой открытый батч), чужие изменения трогать нельзя.
        let mut begun = false;
        let fill = (|| -> Result<()> {
            self.begin_batch()?;
            begun = true;
            let mut ins = self
                .conn
                .prepare_cached("INSERT INTO fts_text_files(rowid, content) VALUES (?1, ?2)")?;
            let mut sel = self.conn.prepare(
                "SELECT file_id, content_blob FROM text_contents WHERE content_blob IS NOT NULL",
            )?;
            let rows = sel.query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<Vec<u8>>>(1)?))
            })?;
            let mut in_batch = 0usize;
            for row in rows {
                let (file_id, blob) = row?;
                let Some(blob) = blob else { continue };
                scanned += 1;
                let bytes = match Self::decode_zstd_safe(&blob) {
                    Ok(b) => b,
                    // Как и в `fts_text_delete`: битый/вредоносный blob не должен
                    // ронять сборку. Слова файла просто не попадут в указатель.
                    Err(e) => {
                        tracing::warn!(
                            "отложенный FTS: разжатие file_id={} не удалось: {}",
                            file_id,
                            e
                        );
                        continue;
                    }
                };
                let Ok(text) = String::from_utf8(bytes) else {
                    continue;
                };
                ins.execute(params![file_id, text])?;
                written += 1;
                in_batch += 1;
                if in_batch >= 2000 {
                    self.commit_batch()?;
                    self.begin_batch()?;
                    in_batch = 0;
                }
            }
            drop(sel);
            drop(ins);
            self.commit_batch()?;
            Ok(())
        })();
        if let Err(e) = fill {
            // Открытая транзакция не должна пережить ошибку: для in-memory она
            // ломает последующий `flush_to_disk`, для файла — следующий BEGIN
            // (watcher / инкремент). Флаг pending остаётся — сборка повторится.
            if begun {
                if let Err(rb) = self.rollback_batch() {
                    tracing::warn!("отложенный FTS: откат после ошибки не удался: {}", rb);
                }
            }
            return Err(e);
        }
        tracing::debug!(
            "отложенный FTS: текстовые файлы — {} из {} за {} мс",
            written,
            scanned,
            t.elapsed().as_millis()
        );

        self.set_fts_build_pending(false)?;
        Ok(())
    }

    // ── Транзакции ───────────────────────────────────────────────────────────

    /// Выполнить функцию внутри транзакции
    pub fn execute_in_transaction<F, T>(&mut self, f: F) -> Result<T>
    where
        F: FnOnce(&rusqlite::Transaction) -> Result<T>,
    {
        let tx = self
            .conn
            .transaction()
            .context("Не удалось начать транзакцию")?;
        let result = f(&tx)?;
        tx.commit().context("Не удалось закоммитить транзакцию")?;
        Ok(result)
    }

    // ── Батч-транзакции ──────────────────────────────────────────────────────

    /// Начать батч-транзакцию для группового INSERT.
    ///
    /// Все последующие операции с БД будут выполняться внутри одной транзакции
    /// до вызова [`commit_batch`]. Это устраняет fsync на каждый INSERT и
    /// существенно ускоряет массовую индексацию.
    pub fn begin_batch(&self) -> Result<()> {
        self.conn
            .execute_batch("BEGIN TRANSACTION")
            .context("begin_batch: не удалось начать транзакцию")?;
        Ok(())
    }

    /// Завершить батч-транзакцию, записав все накопленные изменения на диск.
    ///
    /// Должен вызываться строго после [`begin_batch`]. Пара begin/commit
    /// гарантирует атомарную запись батча файлов.
    pub fn commit_batch(&self) -> Result<()> {
        self.conn
            .execute_batch("COMMIT")
            .context("commit_batch: не удалось закоммитить транзакцию")?;
        Ok(())
    }

    /// Откатить незавершённую батч-транзакцию.
    ///
    /// Нужен на пути обработки ошибки [`commit_batch`]: при `SQLITE_BUSY` на
    /// COMMIT транзакция остаётся открытой, и следующий [`begin_batch`] упал бы
    /// на «cannot start a transaction within a transaction». Если активной
    /// транзакции уже нет (SQLite сам откатил при другой ошибке) — это не
    /// ошибка: отсутствие транзакции проглатываем.
    pub fn rollback_batch(&self) -> Result<()> {
        match self.conn.execute_batch("ROLLBACK") {
            Ok(()) => Ok(()),
            Err(e) => {
                if e.to_string().contains("no transaction is active") {
                    Ok(())
                } else {
                    Err(e).context("rollback_batch: не удалось откатить транзакцию")
                }
            }
        }
    }
}

// ── Вспомогательные функции ───────────────────────────────────────────────────

/// Экранировать спецсимволы FTS5 в поисковом запросе.
///
/// FTS5 интерпретирует дефис как NOT, «+» и «*» как операторы.
/// Если запрос содержит такие символы внутри слова — оборачиваем всё в кавычки,
/// чтобы FTS5 искал буквальную фразу.
///
/// Сама кавычка тоже спецсимвол: внутри фразы её надо УДВОИТЬ, иначе разборщик
/// FTS5 видит незакрытую строку и наружу вылезает `unterminated string` вместо
/// пустого результата.
fn sanitize_fts_query(query: &str) -> String {
    // Проверяем наличие FTS-спецсимволов внутри токенов
    if query.contains('-') || query.contains('+') || query.contains('*') || query.contains('"') {
        format!("\"{}\"", query.replace('"', "\"\""))
    } else {
        query.to_string()
    }
}

/// Построить FTS5-запрос для нечёткого ПОИСКА (search_function/search_class/
/// search_text). В отличие от точного `get_*`, это нечёткий поиск по словам.
///
/// Запрос пользователя часто многословный — это описание («расчёт цены
/// продажи»), а не точное имя символа. Дефолтная семантика FTS5 (неявный AND
/// между словами) для таких запросов почти всегда даёт пусто: ни одна функция
/// не содержит ВСЕ слова сразу (тем более что CamelCase-имя 1С — это один
/// токен). Поэтому:
///   * каждое слово оборачиваем как префиксный терм `"слово"*` (кавычки
///     экранируют любые FTS-спецсимволы внутри токена, `*` — префиксное
///     совпадение: «реализаци» → «РеализацияТоваровУслуг»-токены и т.п.);
///   * термы соединяем через `OR` — совпадение по ЛЮБОМУ слову;
///   * ранжирование `bm25` (на стороне вызывающего SQL) само поднимает наверх
///     записи, где совпало больше слов и где совпадение в `name`, а не в теле.
///
/// Токены без алфанумерик-символов (например, одиночный `_`) отбрасываются —
/// они дают пустой phrase и ломают FTS-парсер. Если значимых токенов не
/// осталось — откатываемся на [`sanitize_fts_query`] (старое поведение).
/// FTS5-запрос «имя целиком» по столбцу `name`: токены имени фразой, в том же
/// разбиении, что у токенайзера (`_` и прочие знаки — разделители). `None`, если
/// в имени нет ни одной буквы или цифры.
fn fts_name_phrase(name: &str) -> Option<String> {
    let tokens: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    (!tokens.is_empty()).then(|| format!("name : \"{}\"", tokens.join(" ")))
}

/// Класс по `id` (`?1`) — столбцы, которые читает `row_to_class`.
const CLASS_BY_ID_SQL: &str = "SELECT c.id, c.file_id, c.name, c.line_start, c.line_end,
        c.bases, c.docstring, c.body, c.node_hash
 FROM classes c WHERE c.id = ?1";

/// Запросы точного имени для [`Storage::exact_name_ids`]. `candidates` —
/// `rowid` по словам запроса в столбце имени (`?1`). `in_scope` — `(file_id,
/// id)` функций или классов файлов, путь которых начинается с `?1` (образец
/// `GLOB`). `by_id` — строка `?1`, если подходят язык (`?2`), ключ и границы
/// длины [`ExactName`] (`?3`-`?5`). `by_name` — `(id, путь файла)` кандидатов
/// `?1` с подходящими языком и именем (`?2`-`?5`), по возрастанию `id`. Первые
/// два читают только индексы.
struct NamedSql {
    candidates: &'static str,
    in_scope: &'static str,
    by_id: &'static str,
    by_name: &'static str,
}

const FUNCTIONS_NAMED_SQL: NamedSql = NamedSql {
    candidates: "SELECT rowid FROM fts_functions WHERE fts_functions MATCH ?1",
    in_scope: "SELECT f.file_id, f.id FROM files fi JOIN functions f ON f.file_id = fi.id
WHERE fi.path GLOB ?1",
    by_id: "SELECT 1
FROM functions f
JOIN files fi ON fi.id = f.file_id
WHERE f.id = ?1 AND (?2 IS NULL OR fi.language = ?2)
  AND length(f.name) BETWEEN ?4 AND ?5 AND lower(unicode_nfc(f.name)) = ?3",
    by_name: "SELECT f.id, fi.path
FROM fts_functions ft
JOIN functions f ON f.id = ft.rowid
JOIN files fi ON fi.id = f.file_id
WHERE fts_functions MATCH ?1 AND (?2 IS NULL OR fi.language = ?2)
  AND length(f.name) BETWEEN ?4 AND ?5 AND lower(unicode_nfc(f.name)) = ?3
ORDER BY ft.rowid",
};

const CLASSES_NAMED_SQL: NamedSql = NamedSql {
    candidates: "SELECT rowid FROM fts_classes WHERE fts_classes MATCH ?1",
    in_scope: "SELECT c.file_id, c.id FROM files fi JOIN classes c ON c.file_id = fi.id
WHERE fi.path GLOB ?1",
    by_id: "SELECT 1
FROM classes c
JOIN files fi ON fi.id = c.file_id
WHERE c.id = ?1 AND (?2 IS NULL OR fi.language = ?2)
  AND length(c.name) BETWEEN ?4 AND ?5 AND lower(unicode_nfc(c.name)) = ?3",
    by_name: "SELECT c.id, fi.path
FROM fts_classes ft
JOIN classes c ON c.id = ft.rowid
JOIN files fi ON fi.id = c.file_id
WHERE fts_classes MATCH ?1 AND (?2 IS NULL OR fi.language = ?2)
  AND length(c.name) BETWEEN ?4 AND ?5 AND lower(unicode_nfc(c.name)) = ?3
ORDER BY ft.rowid",
};

/// Буквальные начала всех вариантов образца пути ([`expand_glob_variants`],
/// [`stable_path_prefix`]); `None`, если хоть у одного варианта начала нет.
fn glob_prefixes(glob: &str) -> Option<Vec<String>> {
    expand_glob_variants(glob)
        .iter()
        .map(|variant| stable_path_prefix(&normalize_glob(variant)).map(str::to_string))
        .collect()
}

/// Символы, в которые при нормализации переходит другой символ целиком
/// (каноническое разложение из одного символа): `K` из знака кельвина U+212A,
/// `;` из греческого вопросительного знака U+037E, `Ω` из знака ома U+2126.
static NORMALIZATION_TARGETS: LazyLock<std::collections::HashSet<char>> = LazyLock::new(|| {
    use unicode_normalization::char::decompose_canonical;
    (0..=u32::from(char::MAX))
        .filter_map(char::from_u32)
        .filter_map(|c| {
            let mut parts = Vec::new();
            decompose_canonical(c, |d| parts.push(d));
            match parts.as_slice() {
                [d] if *d != c => Some(*d),
                _ => None,
            }
        })
        .collect()
});

/// Буквальное начало образца пути, с которого начинается любая
/// Unicode-эквивалентная запись подходящего пути, или `None`, если оно пустое.
/// Образец уже в NFC ([`normalize_glob`]), а путь в индексе хранится как
/// записан на диске: в том числе в разложенной форме (NFD) или с символом,
/// который нормализуется в другой (знак кельвина в `K`). Поэтому начало
/// обрывается на первом знаке образца (`*`, `?`, `[`, `{`, `\`) или на первом
/// символе, который раскладывается, сам комбинирующий или получается из другого
/// при нормализации ([`NORMALIZATION_TARGETS`]), а последний символ перед
/// обрывом снимается: с ним мог сложиться следующий знак.
fn stable_path_prefix(pattern: &str) -> Option<&str> {
    use unicode_normalization::char::{canonical_combining_class, decompose_canonical};
    // Начало последнего символа, вошедшего в буквальное начало: по нему режем.
    let mut last = 0;
    for (i, c) in pattern.char_indices() {
        let mut parts = 0;
        let mut itself = true;
        decompose_canonical(c, |d| {
            parts += 1;
            itself &= d == c;
        });
        let stable = parts == 1
            && itself
            && canonical_combining_class(c) == 0
            && !NORMALIZATION_TARGETS.contains(&c);
        if !stable || matches!(c, '*' | '?' | '[' | '{' | '\\') {
            break;
        }
        last = i;
    }
    let prefix = &pattern[..last];
    (!prefix.is_empty()).then_some(prefix)
}

/// Точное имя в поиске функций и классов: запрос из одного имени (буквы, цифры,
/// `_`) после NFC и `to_lowercase`. Имя в SQL приводится так же — функциями
/// `unicode_nfc` и `lower` этого соединения — и совпадает в любом регистре и в
/// разложенной форме (NFD). Фраза из нескольких
/// слов точного имени не даёт, её порядок — чистый `bm25`.
#[derive(Debug)]
pub(crate) struct ExactName {
    key: String,
    /// Длина имени, при которой оно может совпасть: от составной формы до
    /// разложенной. Встроенный `length` отсекает остальные строки выдачи до
    /// `unicode_nfc` и `lower` — функций на Rust с выделением строки.
    min_len: i64,
    max_len: i64,
}

impl ExactName {
    pub(crate) fn of(query: &str) -> Option<Self> {
        let query = query.trim();
        let nfc: String = query.nfc().collect();
        if nfc.is_empty() || !nfc.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return None;
        }
        let key = nfc.to_lowercase();
        let len = |s: &str| s.chars().count() as i64;
        let nfd = |s: &str| s.nfd().collect::<String>();
        Some(Self {
            min_len: len(&nfc).min(len(&key)),
            max_len: len(&nfd(query)).max(len(&nfd(&key))),
            key,
        })
    }
}

/// Параметры SQL-сортировки «точное имя первым»: ключ и границы длины. Без
/// точного имени границы пусты, и до сравнения имени не доходит.
fn exact_name_params(exact: Option<&ExactName>) -> (String, i64, i64) {
    match exact {
        Some(e) => (e.key.clone(), e.min_len, e.max_len),
        None => (String::new(), -1, -1),
    }
}

fn build_fts_or_query(query: &str) -> String {
    let tokens: Vec<&str> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| t.chars().any(|c| c.is_alphanumeric()))
        .collect();
    if tokens.is_empty() {
        return sanitize_fts_query(query);
    }
    tokens
        .iter()
        .map(|t| format!("\"{}\"*", t))
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// Отсев тела по подстроке — тем же условием REGEXP, что и готовое выражение.
///
/// Прежде подстрока шла через LIKE, а он игнорирует регистр только у латиницы.
/// Тело с `ЗначениеЗаполнено` не проходило отбор по подстроке
/// `значениезаполнено` и не доходило до построчного обхода — хотя тот регистр
/// приводит целиком, вместе с кириллицей. Отсев был строже обхода и выбрасывал
/// ровно то, что обход нашёл бы: поиск молча отвечал «0 совпадений».
///
/// Особые знаки экранируются — подстрока остаётся подстрокой, а не превращается
/// в выражение. Заодно `%` и `_` перестают быть подстановочными знаками LIKE;
/// построчный обход их подстановочными никогда и не считал.
fn body_substring_param(pattern: &str) -> String {
    format!("(?i){}", regex::escape(pattern))
}

/// Нормализация glob-паттерна для SQLite GLOB.
///
/// SQLite GLOB интерпретирует `*` как «любая последовательность символов»,
/// включая `/`. Поэтому `*.py` уже работает рекурсивно.
/// `**` (привычный из shell-glob и .gitignore) — синоним `*` в данном движке,
/// поэтому просто схлопываем все вхождения `**` в `*` для совместимости
/// с привычным синтаксисом, не меняя семантику.
pub(crate) fn normalize_glob(pattern: &str) -> String {
    // Многократная замена для последовательностей `***` и т.п.
    let mut s: String = pattern.nfc().collect();
    while s.contains("**") {
        s = s.replace("**", "*");
    }
    s
}

/// Раскрытие сегмента `**/` в два варианта: «через промежуточные каталоги» и
/// «без них» (находка M-6).
///
/// И SQLite GLOB, и `globset` требуют буквального `/`, который остаётся в
/// образце после схлопывания `**` в `*`. Из-за этого `**/*.md` переставал
/// совпадать с файлами в КОРНЕ репозитория: путь `CHANGELOG.md` разделителя не
/// содержит. Отказ молчаливый — пустая выдача неотличима от «такого нет».
///
/// Поэтому сегмент раскрывается заранее: `**/*.md` → [`*/*.md`, `*.md`],
/// `src/**/mod.rs` → [`src/*/mod.rs`, `src/mod.rs`]. Вызывающая сторона уже
/// соединяет варианты через `OR`, поэтому её менять не нужно.
///
/// Несколько сегментов — произведение вариантов (cap 64, как у brace-групп);
/// при переполнении возвращается исходный образец.
pub(crate) fn expand_doublestar(pattern: &str) -> Vec<String> {
    const CAP: usize = 64;
    let Some(pos) = pattern.find("**/") else {
        return vec![pattern.to_string()];
    };
    let prefix = &pattern[..pos];
    let suffix = &pattern[pos + 3..];
    let mut out = Vec::new();
    for tail in expand_doublestar(suffix) {
        out.push(format!("{prefix}*/{tail}"));
        out.push(format!("{prefix}{tail}"));
        if out.len() > CAP {
            return vec![pattern.to_string()];
        }
    }
    out
}

/// Полное раскрытие образца пути: сначала brace-альтернативы `{a,b}`, затем
/// сегменты `**/`. Единая точка для всех путевых фильтров — SQL-пушдаун
/// (`grep_*`, `list_files`) и пост-фильтр через `globset` в MCP-слое.
pub(crate) fn expand_glob_variants(pattern: &str) -> Vec<String> {
    expand_glob_braces(strip_current_dir(pattern))
        .iter()
        .flat_map(|p| expand_doublestar(p))
        .collect()
}

/// Путь без `./` в начале: так его печатают `find` и `rg`, а в индексе пути
/// записаны от корня репозитория (#210).
pub(crate) fn strip_current_dir(mut path: &str) -> &str {
    while let Some(rest) = path.strip_prefix("./").or_else(|| path.strip_prefix(".\\")) {
        path = rest;
    }
    path
}

/// Раскрытие brace-альтернатив `{a,b}` в набор паттернов (W12-mini).
///
/// SQLite GLOB не поддерживает альтернацию — паттерн `**/*.{bsl,xml}` молча
/// не находил ничего. Раскрываем в несколько паттернов, которые вызывающая
/// сторона соединяет через `OR`: `*/*.bsl`, `*/*.xml`.
///
/// Несколько групп — декартово произведение (cap 64 вариантов). Вложенные
/// группы `{a,{b,c}}` не поддерживаются (как и в globset) — паттерн
/// возвращается как есть. Без braces — единственный исходный паттерн.
pub(crate) fn expand_glob_braces(pattern: &str) -> Vec<String> {
    const CAP: usize = 64;
    if let Some(open) = pattern.find('{') {
        if let Some(close_rel) = pattern[open..].find('}') {
            let close = open + close_rel;
            let inner = &pattern[open + 1..close];
            if !inner.is_empty() && !inner.contains('{') {
                let prefix = &pattern[..open];
                let suffix = &pattern[close + 1..];
                let mut out: Vec<String> = Vec::new();
                for alt in inner.split(',') {
                    let combined = format!("{}{}{}", prefix, alt, suffix);
                    for expanded in expand_glob_braces(&combined) {
                        out.push(expanded);
                        if out.len() > CAP {
                            return vec![pattern.to_string()];
                        }
                    }
                }
                return out;
            }
        }
    }
    vec![pattern.to_string()]
}

/// Текст файла из его байтов: UTF-8 без метки порядка байтов.
///
/// Содержимое хранится как в файле, а модули и XML выгрузки 1С начинаются
/// с U+FEFF. Метка — признак кодировки, а не текст: с ней якорь `^` не
/// совпадает на первой строке, а читатель файла получает невидимый символ
/// перед первым. Через эту функцию текст получают поиск, чтение файла из
/// индекса и чтение его версии из истории git.
pub(crate) fn text_without_bom(
    bytes: Vec<u8>,
) -> std::result::Result<String, std::string::FromUtf8Error> {
    let mut text = String::from_utf8(bytes)?;
    if text.starts_with('\u{feff}') {
        text.drain(..'\u{feff}'.len_utf8());
    }
    Ok(text)
}

/// Слайс контента по диапазону строк (1-based, inclusive) + применение
/// soft-cap по числу строк / байтам и hard-cap (отказ).
///
/// * `line_start`/`line_end` — `Some(_)` — диапазон, `None` — весь файл
/// * `soft_cap_lines` — если итог > этого, обрезается и `truncated=true`
/// * `soft_cap_bytes` — то же по байтам
/// * `hard_cap_bytes` — если результирующий контент превысит этот предел
///   ДАЖЕ после диапазона — функция возвращает Err.
///
/// Возвращает `(content, lines_returned, truncated)`.
pub(crate) fn slice_with_caps(
    content: &str,
    line_start: Option<usize>,
    line_end: Option<usize>,
    soft_cap_lines: usize,
    soft_cap_bytes: usize,
    hard_cap_bytes: usize,
) -> Result<(String, usize, bool)> {
    // `lines()` теряет трейлинг-newline; для read_file семантически достаточно
    // вернуть строки через '\n' — UI-различие незначимо.
    let all_lines: Vec<&str> = content.lines().collect();
    let total = all_lines.len();
    let (start_idx, end_idx) = match (line_start, line_end) {
        (None, None) => (0, total),
        (Some(s), None) => (s.saturating_sub(1).min(total), total),
        (None, Some(e)) => (0, e.min(total)),
        (Some(s), Some(e)) => (s.saturating_sub(1).min(total), e.min(total)),
    };
    if start_idx > end_idx {
        // Пустой диапазон — возвращаем пусто без ошибки.
        return Ok((String::new(), 0, false));
    }
    let slice_len = end_idx - start_idx;

    // Hard-cap: если запрошенный диапазон по байтам превышает hard_cap — отказ.
    // Считаем байты конкатенированных строк + переносы.
    let est_bytes: usize = all_lines[start_idx..end_idx]
        .iter()
        .map(|l| l.len() + 1)
        .sum();
    if est_bytes > hard_cap_bytes {
        anyhow::bail!(
            "read_file: запрошенный диапазон ~{} байт превышает hard-cap {} байт. \
             Уточните line_start/line_end.",
            est_bytes,
            hard_cap_bytes
        );
    }

    // Soft-cap: применяем меньшее из двух (по строкам / по байтам).
    let mut take_n = slice_len.min(soft_cap_lines);
    // По байтам: укорачиваем до тех пор, пока не вписываемся.
    let mut acc_bytes: usize = 0;
    let mut byte_take_n: usize = 0;
    for line in all_lines[start_idx..start_idx + take_n].iter() {
        let next = acc_bytes + line.len() + 1;
        if next > soft_cap_bytes {
            break;
        }
        acc_bytes = next;
        byte_take_n += 1;
    }
    if byte_take_n < take_n {
        take_n = byte_take_n;
    }
    // H-6: не поместилась ни одна строка — значит первая строка диапазона сама
    // длиннее мягкого лимита (минифицированный js/css/json — одна строка на весь
    // файл). Раньше наружу уходило пустое содержимое при `truncated=true`, и файл
    // был нечитаем ни целиком, ни диапазоном: строка-то одна. Отдаём её начало,
    // обрезанное по границе символа, — пустая выдача неотличима от пустого файла.
    if take_n == 0 && slice_len > 0 {
        let first = all_lines[start_idx];
        let mut cut = soft_cap_bytes.min(first.len());
        while cut > 0 && !first.is_char_boundary(cut) {
            cut -= 1;
        }
        return Ok((first[..cut].to_string(), 1, true));
    }
    let truncated = take_n < slice_len;

    let body: String = all_lines[start_idx..start_idx + take_n].join("\n");
    Ok((body, take_n, truncated))
}

/// Пояснение к строке, от которой `slice_with_caps` отдал только начало.
fn cut_line_hint(
    content: &str,
    line_start: Option<usize>,
    shown: &str,
    truncated: bool,
) -> Option<String> {
    let number = line_start.unwrap_or(1).max(1);
    let line = content.lines().nth(number - 1).filter(|_| truncated)?;
    (shown.len() < line.len()).then(|| {
        format!(
            "Строка {number} длиннее предела ответа: показано её начало, {} байт из {}.",
            shown.len(),
            line.len()
        )
    })
}

// ── Вспомогательные функции маппинга строк ───────────────────────────────────

fn row_to_file(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileRecord> {
    Ok(FileRecord {
        id: Some(row.get(0)?),
        path: row.get(1)?,
        content_hash: row.get(2)?,
        language: row.get(3)?,
        lines_total: row.get::<_, i64>(4)? as usize,
        indexed_at: row.get(5)?,
        mtime: row.get(6)?,
        file_size: row.get(7)?,
    })
}

/// Столбцы `functions` в том порядке, в каком их читает [`row_to_function`].
/// Список один на все запросы, чтобы SELECT и разбор строки не расходились.
const FUNCTION_COLUMNS: [&str; 14] = [
    "id",
    "file_id",
    "name",
    "qualified_name",
    "line_start",
    "line_end",
    "args",
    "return_type",
    "docstring",
    "body",
    "is_async",
    "node_hash",
    "override_type",
    "override_target",
];

/// Список столбцов функции для SELECT. `prefix` — псевдоним таблицы
/// `functions` с точкой (`"f."`) либо пустая строка, если таблица в запросе одна.
fn function_columns(prefix: &str) -> String {
    FUNCTION_COLUMNS
        .iter()
        .map(|column| format!("{prefix}{column}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn row_to_function(row: &rusqlite::Row<'_>) -> rusqlite::Result<FunctionRecord> {
    Ok(FunctionRecord {
        id: Some(row.get(0)?),
        file_id: row.get(1)?,
        // Путь заполняет MCP-слой при выдаче (см. FunctionRecord::path).
        path: None,
        name: row.get(2)?,
        qualified_name: row.get(3)?,
        line_start: row.get::<_, i64>(4)? as usize,
        line_end: row.get::<_, i64>(5)? as usize,
        args: row.get(6)?,
        return_type: row.get(7)?,
        docstring: row.get(8)?,
        body: row.get(9)?,
        is_async: row.get::<_, i32>(10)? != 0,
        node_hash: row.get(11)?,
        override_type: row.get(12)?,
        override_target: row.get(13)?,
    })
}

fn row_to_class(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClassRecord> {
    Ok(ClassRecord {
        id: Some(row.get(0)?),
        file_id: row.get(1)?,
        // Путь заполняет MCP-слой при выдаче (см. ClassRecord::path).
        path: None,
        name: row.get(2)?,
        line_start: row.get::<_, i64>(3)? as usize,
        line_end: row.get::<_, i64>(4)? as usize,
        bases: row.get(5)?,
        docstring: row.get(6)?,
        body: row.get(7)?,
        node_hash: row.get(8)?,
    })
}

fn row_to_import(row: &rusqlite::Row<'_>) -> rusqlite::Result<ImportRecord> {
    Ok(ImportRecord {
        id: Some(row.get(0)?),
        file_id: row.get(1)?,
        module: row.get(2)?,
        name: row.get(3)?,
        alias: row.get(4)?,
        line: row.get::<_, i64>(5)? as usize,
        kind: row.get(6)?,
    })
}

fn row_to_call(row: &rusqlite::Row<'_>) -> rusqlite::Result<CallRecord> {
    Ok(CallRecord {
        id: Some(row.get(0)?),
        file_id: row.get(1)?,
        caller: row.get(2)?,
        callee: row.get(3)?,
        line: row.get::<_, i64>(4)? as usize,
    })
}

fn row_to_variable(row: &rusqlite::Row<'_>) -> rusqlite::Result<VariableRecord> {
    Ok(VariableRecord {
        id: Some(row.get(0)?),
        file_id: row.get(1)?,
        name: row.get(2)?,
        value: row.get(3)?,
        line: row.get::<_, i64>(4)? as usize,
    })
}

// ── Тесты ────────────────────────────────────────────────────────────────────

// ── Массовая запись: накопитель многострочных INSERT ─────────────────────

/// Накопитель строк символов для массовой записи.
///
/// Одна строка — один `execute` подготовленного выражения: на выгрузке УТ
/// это ~4 млн вызовов только для `calls`, и массовая запись упирается в
/// число вызовов SQLite, а не в объём данных. Здесь строки копятся и
/// сбрасываются многострочными `INSERT ... VALUES (…),(…)`: тот же объём
/// пишется тысячами запросов вместо миллионов.
///
/// Записи разных файлов сбрасываются вместе — это безопасно: построчные
/// `DELETE` прежних строк файла идут ДО накопления его записей
/// (см. `Indexer::write_code_to_db_accum`), а между файлами конфликтов нет.
#[derive(Default)]
pub struct WriteAccum {
    functions: Vec<FunctionRecord>,
    classes: Vec<ClassRecord>,
    imports: Vec<ImportRecord>,
    calls: Vec<CallRecord>,
    variables: Vec<VariableRecord>,
}

/// Размеры буферов [`WriteAccum`] на момент [`WriteAccum::checkpoint`].
#[derive(Clone, Copy)]
pub struct WriteAccumCheckpoint {
    functions: usize,
    classes: usize,
    imports: usize,
    calls: usize,
    variables: usize,
}

impl WriteAccum {
    /// Порог сброса в строках: подобран так, чтобы уложиться в лимит
    /// параметров SQLite (обычно 32 766) с запасом, но не мельчить: чем
    /// крупнее пачка, тем меньше накладных расходов на запрос.
    const FUNCTION_ROWS: usize = 800; // 13 колонок → 10 400 параметров
    const CLASS_ROWS: usize = 1500; // 8 → 12 000
    const IMPORT_ROWS: usize = 3000; // 6 → 18 000
    const CALL_ROWS: usize = 4000; // 4 → 16 000
    const VARIABLE_ROWS: usize = 3000; // 4 → 12 000

    pub fn push_function(&mut self, storage: &Storage, record: FunctionRecord) -> Result<()> {
        self.functions.push(record);
        if self.functions.len() >= Self::FUNCTION_ROWS {
            self.flush_functions(storage)?;
        }
        Ok(())
    }

    pub fn push_class(&mut self, storage: &Storage, record: ClassRecord) -> Result<()> {
        self.classes.push(record);
        if self.classes.len() >= Self::CLASS_ROWS {
            self.flush_classes(storage)?;
        }
        Ok(())
    }

    pub fn push_import(&mut self, storage: &Storage, record: ImportRecord) -> Result<()> {
        self.imports.push(record);
        if self.imports.len() >= Self::IMPORT_ROWS {
            self.flush_imports(storage)?;
        }
        Ok(())
    }

    pub fn push_call(&mut self, storage: &Storage, record: CallRecord) -> Result<()> {
        self.calls.push(record);
        if self.calls.len() >= Self::CALL_ROWS {
            self.flush_calls(storage)?;
        }
        Ok(())
    }

    pub fn push_variable(&mut self, storage: &Storage, record: VariableRecord) -> Result<()> {
        self.variables.push(record);
        if self.variables.len() >= Self::VARIABLE_ROWS {
            self.flush_variables(storage)?;
        }
        Ok(())
    }

    /// Сбросить все остатки. Вызывать перед `commit_batch` порции.
    pub fn flush(&mut self, storage: &Storage) -> Result<()> {
        self.flush_functions(storage)?;
        self.flush_classes(storage)?;
        self.flush_imports(storage)?;
        self.flush_calls(storage)?;
        self.flush_variables(storage)?;
        Ok(())
    }

    /// Запомнить текущие размеры буферов — до записи очередного файла.
    /// Используется вместе с [`Self::truncate`] на пути ошибки.
    pub fn checkpoint(&self) -> WriteAccumCheckpoint {
        WriteAccumCheckpoint {
            functions: self.functions.len(),
            classes: self.classes.len(),
            imports: self.imports.len(),
            calls: self.calls.len(),
            variables: self.variables.len(),
        }
    }

    /// Откатить накопленное до позиции `checkpoint`. Нужен, когда запись файла
    /// упала после части `push_*`: без этого его строки уехали бы в ближайший
    /// коммит, а сам файл остался бы помечен проиндексированным (mtime+hash) —
    /// resume пропустил бы его, и символы потерялись бы навсегда.
    pub fn truncate(&mut self, checkpoint: WriteAccumCheckpoint) {
        self.functions.truncate(checkpoint.functions);
        self.classes.truncate(checkpoint.classes);
        self.imports.truncate(checkpoint.imports);
        self.calls.truncate(checkpoint.calls);
        self.variables.truncate(checkpoint.variables);
    }

    fn flush_functions(&mut self, storage: &Storage) -> Result<()> {
        if self.functions.is_empty() {
            return Ok(());
        }
        const HEAD: &str = "functions (file_id, name, qualified_name, line_start, \
             line_end, args, return_type, docstring, body, is_async, node_hash, \
             override_type, override_target)";
        let starts: Vec<i64> = self.functions.iter().map(|r| r.line_start as i64).collect();
        let ends: Vec<i64> = self.functions.iter().map(|r| r.line_end as i64).collect();
        let async_flags: Vec<i32> = self.functions.iter().map(|r| r.is_async as i32).collect();
        for chunk_start in (0..self.functions.len()).step_by(Self::FUNCTION_ROWS) {
            let chunk_end = (chunk_start + Self::FUNCTION_ROWS).min(self.functions.len());
            let sql = multi_row_insert_sql(HEAD, 13, chunk_end - chunk_start);
            let mut args: Vec<&dyn rusqlite::ToSql> =
                Vec::with_capacity((chunk_end - chunk_start) * 13);
            for i in chunk_start..chunk_end {
                let r = &self.functions[i];
                args.push(&r.file_id);
                args.push(&r.name);
                args.push(&r.qualified_name);
                args.push(&starts[i]);
                args.push(&ends[i]);
                args.push(&r.args);
                args.push(&r.return_type);
                args.push(&r.docstring);
                args.push(&r.body);
                args.push(&async_flags[i]);
                args.push(&r.node_hash);
                args.push(&r.override_type);
                args.push(&r.override_target);
            }
            exec_multi(storage, &sql, &args)?;
        }
        self.functions.clear();
        Ok(())
    }

    fn flush_classes(&mut self, storage: &Storage) -> Result<()> {
        if self.classes.is_empty() {
            return Ok(());
        }
        const HEAD: &str = "classes (file_id, name, line_start, line_end, bases, \
             docstring, body, node_hash)";
        let starts: Vec<i64> = self.classes.iter().map(|r| r.line_start as i64).collect();
        let ends: Vec<i64> = self.classes.iter().map(|r| r.line_end as i64).collect();
        for chunk_start in (0..self.classes.len()).step_by(Self::CLASS_ROWS) {
            let chunk_end = (chunk_start + Self::CLASS_ROWS).min(self.classes.len());
            let sql = multi_row_insert_sql(HEAD, 8, chunk_end - chunk_start);
            let mut args: Vec<&dyn rusqlite::ToSql> =
                Vec::with_capacity((chunk_end - chunk_start) * 8);
            for i in chunk_start..chunk_end {
                let r = &self.classes[i];
                args.push(&r.file_id);
                args.push(&r.name);
                args.push(&starts[i]);
                args.push(&ends[i]);
                args.push(&r.bases);
                args.push(&r.docstring);
                args.push(&r.body);
                args.push(&r.node_hash);
            }
            exec_multi(storage, &sql, &args)?;
        }
        self.classes.clear();
        Ok(())
    }

    fn flush_imports(&mut self, storage: &Storage) -> Result<()> {
        if self.imports.is_empty() {
            return Ok(());
        }
        const HEAD: &str = "imports (file_id, module, name, alias, line, kind)";
        let lines: Vec<i64> = self.imports.iter().map(|r| r.line as i64).collect();
        for chunk_start in (0..self.imports.len()).step_by(Self::IMPORT_ROWS) {
            let chunk_end = (chunk_start + Self::IMPORT_ROWS).min(self.imports.len());
            let chunk = &self.imports[chunk_start..chunk_end];
            let sql = multi_row_insert_sql(HEAD, 6, chunk.len());
            let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 6);
            for (r, line) in chunk.iter().zip(lines[chunk_start..chunk_end].iter()) {
                args.push(&r.file_id);
                args.push(&r.module);
                args.push(&r.name);
                args.push(&r.alias);
                args.push(line);
                args.push(&r.kind);
            }
            exec_multi(storage, &sql, &args)?;
        }
        self.imports.clear();
        Ok(())
    }

    fn flush_calls(&mut self, storage: &Storage) -> Result<()> {
        if self.calls.is_empty() {
            return Ok(());
        }
        const HEAD: &str = "calls (file_id, caller, callee, line)";
        let lines: Vec<i64> = self.calls.iter().map(|r| r.line as i64).collect();
        for chunk_start in (0..self.calls.len()).step_by(Self::CALL_ROWS) {
            let chunk_end = (chunk_start + Self::CALL_ROWS).min(self.calls.len());
            let chunk = &self.calls[chunk_start..chunk_end];
            let sql = multi_row_insert_sql(HEAD, 4, chunk.len());
            let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 4);
            for (r, line) in chunk.iter().zip(lines[chunk_start..chunk_end].iter()) {
                args.push(&r.file_id);
                args.push(&r.caller);
                args.push(&r.callee);
                args.push(line);
            }
            exec_multi(storage, &sql, &args)?;
        }
        self.calls.clear();
        Ok(())
    }

    fn flush_variables(&mut self, storage: &Storage) -> Result<()> {
        if self.variables.is_empty() {
            return Ok(());
        }
        const HEAD: &str = "variables (file_id, name, value, line)";
        let lines: Vec<i64> = self.variables.iter().map(|r| r.line as i64).collect();
        for chunk_start in (0..self.variables.len()).step_by(Self::VARIABLE_ROWS) {
            let chunk_end = (chunk_start + Self::VARIABLE_ROWS).min(self.variables.len());
            let chunk = &self.variables[chunk_start..chunk_end];
            let sql = multi_row_insert_sql(HEAD, 4, chunk.len());
            let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() * 4);
            for (r, line) in chunk.iter().zip(lines[chunk_start..chunk_end].iter()) {
                args.push(&r.file_id);
                args.push(&r.name);
                args.push(&r.value);
                args.push(line);
            }
            exec_multi(storage, &sql, &args)?;
        }
        self.variables.clear();
        Ok(())
    }
}

/// SQL многострочного `INSERT`: `<head> VALUES (?,…),(?,…),…`.
fn multi_row_insert_sql(head: &str, cols: usize, rows: usize) -> String {
    let mut group = String::with_capacity(cols * 2 + 2);
    group.push('(');
    for i in 0..cols {
        if i > 0 {
            group.push(',');
        }
        group.push('?');
    }
    group.push(')');
    let mut sql = String::with_capacity(head.len() + rows * (group.len() + 1));
    sql.push_str("INSERT INTO ");
    sql.push_str(head);
    sql.push_str(" VALUES ");
    for i in 0..rows {
        if i > 0 {
            sql.push(',');
        }
        sql.push_str(&group);
    }
    sql
}

/// Выполнить многострочный INSERT с плоским списком параметров.
fn exec_multi(storage: &Storage, sql: &str, args: &[&dyn rusqlite::ToSql]) -> Result<()> {
    let mut stmt = storage.conn.prepare_cached(sql)?;
    stmt.execute(rusqlite::params_from_iter(args.iter().copied()))
        .context("exec_multi: многострочный INSERT")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_batch_снимает_транзакцию_и_идемпотентен() {
        let storage = Storage::open_in_memory().unwrap();
        // Начатую транзакцию откат штатно снимает.
        storage.begin_batch().unwrap();
        storage.rollback_batch().unwrap();
        // Повторный откат без активной транзакции — не ошибка (проглатывается).
        storage.rollback_batch().unwrap();
        // После отката снова можно начать транзакцию — соединение НЕ заклинило
        // на «cannot start a transaction within a transaction».
        storage.begin_batch().unwrap();
        storage.rollback_batch().unwrap();
    }

    #[test]
    fn write_accum_truncate_откатывает_только_новые_строки() {
        let storage = Storage::open_in_memory().unwrap();
        let record = |name: &str| VariableRecord {
            id: None,
            file_id: 1,
            name: name.to_string(),
            value: Some("1".to_string()),
            line: 1,
        };
        let mut accum = WriteAccum::default();
        accum.push_variable(&storage, record("до")).unwrap();
        let checkpoint = accum.checkpoint();
        accum.push_variable(&storage, record("после-1")).unwrap();
        accum.push_variable(&storage, record("после-2")).unwrap();
        accum.truncate(checkpoint);
        assert_eq!(
            accum.variables.len(),
            1,
            "осталась только строка до отметки"
        );
        assert_eq!(accum.variables[0].name, "до");
    }

    #[test]
    fn unicode_lower_upper_handles_cyrillic() {
        // Встроенный SQLite lower() понижает только латиницу; наш override
        // должен складывать регистр и у кириллицы — иначе срез по русским
        // именам метаданных через lower() пуст (баг bsl_sql на УТ-11).
        let st = Storage::open_in_memory().unwrap();
        let conn = st.conn();

        let lo: String = conn
            .query_row("SELECT lower('ЭДО')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(lo, "эдо");

        let up: String = conn
            .query_row("SELECT upper('заказклиента')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(up, "ЗАКАЗКЛИЕНТА");

        // Смешанная строка: латиница тоже понижается, NULL остаётся NULL.
        let mixed: String = conn
            .query_row("SELECT lower('ЭДО_v2_ABC')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mixed, "эдо_v2_abc");
        let is_null: bool = conn
            .query_row("SELECT lower(NULL) IS NULL", [], |r| r.get(0))
            .unwrap();
        assert!(is_null);

        // Главный сценарий бага: LIKE по lower() находит русское имя.
        let cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM (SELECT 'Документ.ЭлектронныйДокумент' AS name) \
                 WHERE lower(name) LIKE '%электронный%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 1);
    }

    /// Вспомогательный FileRecord для тестов
    fn make_file(path: &str) -> FileRecord {
        FileRecord {
            id: None,
            path: path.to_string(),
            content_hash: "abc123".to_string(),
            language: "python".to_string(),
            lines_total: 100,
            indexed_at: "2026-01-01T00:00:00".to_string(),
            mtime: None,
            file_size: None,
        }
    }

    #[test]
    fn unicode_path_lookup_and_glob_preserve_physical_name() {
        let storage = Storage::open_in_memory().unwrap();
        let physical = "dir/Тестовыи\u{306}.py";
        let file_id = storage.upsert_file(&make_file(physical)).unwrap();
        storage
            .upsert_file_content(file_id, "needle", 4096)
            .unwrap();
        let stat = storage.stat_file_meta("dir/Тестовый.py").unwrap();
        assert!(stat.exists);
        assert_eq!(stat.path, physical);
        let (matches, _, _) = storage
            .grep_code_filtered("needle", Some("dir/Тестовый.py"), None, 10, 0, 1000)
            .unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path, physical);
        let (matches, _, _) = storage
            .grep_code_filtered("needle", Some("dir/Тестовы?.py"), None, 10, 0, 1000)
            .unwrap();
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn unicode_path_lookup_rejects_ambiguous_equivalent_names() {
        let storage = Storage::open_in_memory().unwrap();
        storage.upsert_file(&make_file("й/ё.py")).unwrap();
        storage
            .upsert_file(&make_file("и\u{306}/е\u{308}.py"))
            .unwrap();
        assert!(storage.resolve_user_path("й/е\u{308}.py").is_err());
        assert_eq!(
            storage.resolve_user_path("й/ё.py").unwrap().as_deref(),
            Some("й/ё.py")
        );
    }

    #[test]
    fn unicode_path_lookup_supports_non_ascii_equivalent_of_ascii() {
        let storage = Storage::open_in_memory().unwrap();
        storage.upsert_file(&make_file("dir/K.py")).unwrap();
        assert_eq!(
            storage.resolve_user_path("dir/K.py").unwrap().as_deref(),
            Some("dir/K.py")
        );
    }

    /// Вспомогательный FunctionRecord для тестов
    fn make_function(file_id: i64, name: &str) -> FunctionRecord {
        FunctionRecord {
            id: None,
            file_id,
            name: name.to_string(),
            qualified_name: Some(format!("module.{name}")),
            line_start: 1,
            line_end: 10,
            args: Some("(x, y)".to_string()),
            return_type: Some("int".to_string()),
            docstring: Some(format!("Вычисляет {name}")),
            body: format!("def {name}(x, y):\n    return x + y"),
            is_async: false,
            node_hash: "hash123".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn unicode_function_name_lookup_accepts_both_forms() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage.upsert_file(&make_file("sample.py")).unwrap();
        storage
            .insert_functions(&[
                make_function(file_id, "Первый"),
                make_function(file_id, "Второи\u{306}"),
            ])
            .unwrap();
        assert_eq!(
            storage.get_function_by_name("Первыи\u{306}").unwrap()[0].name,
            "Первый"
        );
        assert_eq!(
            storage.get_function_by_name("Второй").unwrap()[0].name,
            "Второи\u{306}"
        );
        let plan: String = storage
            .conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT name FROM functions WHERE unicode_nfc(name) = ?1",
                ["ОтсутствующееИмя"],
                |row| row.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("SEARCH") && plan.contains("idx_functions_name_nfc"),
            "{plan}"
        );
    }

    #[test]
    fn test_create_and_query_file() {
        let storage = Storage::open_in_memory().expect("Ошибка создания in-memory БД");

        let rec = make_file("/src/main.py");
        let id = storage.upsert_file(&rec).expect("upsert_file");
        assert!(id > 0, "id должен быть положительным");

        let found = storage
            .get_file_by_path("/src/main.py")
            .expect("get_file_by_path")
            .expect("файл должен существовать");
        assert_eq!(found.path, "/src/main.py");
        assert_eq!(found.language, "python");
        assert_eq!(found.lines_total, 100);
    }

    #[test]
    fn test_upsert_updates_existing() {
        let storage = Storage::open_in_memory().expect("Ошибка создания in-memory БД");

        let rec = make_file("/src/utils.py");
        let id1 = storage.upsert_file(&rec).expect("первый upsert");

        // Обновляем hash
        let mut rec2 = rec.clone();
        rec2.content_hash = "newHash".to_string();
        rec2.lines_total = 200;
        let id2 = storage.upsert_file(&rec2).expect("второй upsert");

        assert_eq!(id1, id2, "id не должен меняться при обновлении");
        let found = storage.get_file_by_path("/src/utils.py").unwrap().unwrap();
        assert_eq!(found.content_hash, "newHash");
        assert_eq!(found.lines_total, 200);
    }

    #[test]
    fn test_functions_crud() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");

        let file_id = storage.upsert_file(&make_file("/src/funcs.py")).unwrap();
        let funcs = vec![
            make_function(file_id, "add"),
            make_function(file_id, "subtract"),
        ];
        storage.insert_functions(&funcs).expect("insert_functions");

        // Поиск по точному имени
        let found = storage
            .get_function_by_name("add")
            .expect("get_function_by_name");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "add");

        // Удаление
        storage
            .delete_functions_by_file(file_id)
            .expect("delete_functions_by_file");
        let empty = storage.get_function_by_name("add").unwrap();
        assert!(empty.is_empty(), "после удаления функций не должно быть");
    }

    #[test]
    fn test_fts_search() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");

        let file_id = storage.upsert_file(&make_file("/src/algo.py")).unwrap();
        let funcs = vec![
            FunctionRecord {
                id: None,
                file_id,
                name: "binary_search".to_string(),
                qualified_name: None,
                line_start: 1,
                line_end: 20,
                args: Some("(arr, target)".to_string()),
                return_type: Some("int".to_string()),
                docstring: Some("Бинарный поиск в отсортированном массиве".to_string()),
                body: "def binary_search(arr, target):\n    pass".to_string(),
                is_async: false,
                node_hash: "hs1".to_string(),
                ..Default::default()
            },
            FunctionRecord {
                id: None,
                file_id,
                name: "linear_scan".to_string(),
                qualified_name: None,
                line_start: 22,
                line_end: 30,
                args: None,
                return_type: None,
                docstring: Some("Линейный обход списка".to_string()),
                body: "def linear_scan():\n    pass".to_string(),
                is_async: false,
                node_hash: "hs2".to_string(),
                ..Default::default()
            },
        ];
        storage.insert_functions(&funcs).unwrap();

        // FTS-поиск по слову в имени
        let results = storage
            .search_functions("binary_search", 10, None)
            .expect("search_functions");
        assert_eq!(results.len(), 1, "должна найтись ровно одна функция");
        assert_eq!(results[0].name, "binary_search");
    }

    #[test]
    fn test_get_function_ci_fallback_cyrillic() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");
        let file_id = storage.upsert_file(&make_file("/src/Module.bsl")).unwrap();
        storage
            .insert_functions(&[
                make_function(file_id, "ЗаполнитьЖурналОперацийМаксимо"),
                make_function(file_id, "ПолучитьОперацииWS_IBS_MATRECTRANS"),
            ])
            .unwrap();

        // Точное совпадение по регистру — работает как прежде.
        assert_eq!(
            storage
                .get_function_by_name("ЗаполнитьЖурналОперацийМаксимо")
                .unwrap()
                .len(),
            1,
        );
        // Другой регистр кириллицы → точный (побайтовый) поиск пуст.
        assert!(
            storage
                .get_function_by_name("заполнитьжурналоперациймаксимо")
                .unwrap()
                .is_empty(),
            "точный поиск обязан быть регистрозависимым (fast-path без изменений)",
        );
        // ci-fallback находит по имени независимо от регистра.
        let ci = storage
            .get_function_by_name_ci("заполнитьжурналоперациймаксимо")
            .unwrap();
        assert_eq!(ci.len(), 1, "ci-fallback должен найти функцию");
        assert_eq!(ci[0].name, "ЗаполнитьЖурналОперацийМаксимо");
        // Имя службы с подчёркиваниями (unicode61 бьёт по '_') — тоже находится.
        let ci2 = storage
            .get_function_by_name_ci("получитьоперацииws_ibs_matrectrans")
            .unwrap();
        assert_eq!(ci2.len(), 1, "имя с подчёркиваниями должно находиться ci");
        assert_eq!(ci2[0].name, "ПолучитьОперацииWS_IBS_MATRECTRANS");
        // Несуществующее имя — пусто (не ложное срабатывание по подстроке).
        assert!(
            storage
                .get_function_by_name_ci("несуществующаяфункция")
                .unwrap()
                .is_empty(),
            "ci-fallback не должен возвращать посторонние функции",
        );
    }

    #[test]
    fn test_get_function_ci_fallback_finds_every_definition() {
        // Частое имя: кандидаты брались первой сотней полнотекстового поиска по
        // всем столбцам с префиксом, и её занимали `Отключить…`-соседи, а часть
        // определений самого `Отключить` молча терялась.
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");
        let mut functions = Vec::new();
        for i in 0..150 {
            let file_id = storage
                .upsert_file(&make_file(&format!("/src/Соседи{i}.bsl")))
                .unwrap();
            let mut f = make_function(file_id, &format!("ОтключитьОбработчик{i}"));
            f.body =
                format!("Процедура ОтключитьОбработчик{i}()\n    Отключить();\nКонецПроцедуры");
            functions.push(f);
        }
        for i in 0..5 {
            let file_id = storage
                .upsert_file(&make_file(&format!("/src/Модуль{i}.bsl")))
                .unwrap();
            let mut f = make_function(file_id, "Отключить");
            f.body = "Процедура Отключить() Экспорт\nКонецПроцедуры".to_string();
            functions.push(f);
        }
        storage.insert_functions(&functions).unwrap();

        let ci = storage.get_function_by_name_ci("отключить").unwrap();
        assert_eq!(
            ci.len(),
            5,
            "все определения, а не те, что попали в первую сотню"
        );
        assert!(ci.iter().all(|f| f.name == "Отключить"));
    }

    /// Сто пятьдесят функций `{name}Обработчик{i}` дважды зовут `name` в теле и
    /// по bm25 обгоняют определения `stored` (`defs` штук).
    fn crowd_around(storage: &Storage, name: &str, stored: &str, defs: usize) {
        let mut functions = Vec::new();
        for i in 0..150 {
            let file_id = storage
                .upsert_file(&make_file(&format!("/src/{name}Соседи{i}.bsl")))
                .unwrap();
            let mut f = make_function(file_id, &format!("{name}Обработчик{i}"));
            f.body = format!(
                "Процедура {name}Обработчик{i}()\n    {name}();\n    {name}();\nКонецПроцедуры"
            );
            functions.push(f);
        }
        for i in 0..defs {
            let file_id = storage
                .upsert_file(&make_file(&format!("/src/{name}{i}.bsl")))
                .unwrap();
            functions.push(make_function(file_id, stored));
        }
        storage.insert_functions(&functions).unwrap();
    }

    #[test]
    fn test_search_functions_puts_exact_name_first() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");
        crowd_around(&storage, "Отключить", "Отключить", 3);
        // Имена той же длины, что «Отключить»: сравнение имени для них идёт, но не
        // совпадает, и место в выдаче остаётся за bm25.
        let same_len = storage
            .upsert_file(&make_file("/src/Включить.bsl"))
            .unwrap();
        let same_len: Vec<_> = ["ВключитьА", "ВключитьБ"]
            .into_iter()
            .map(|name| {
                let mut f = make_function(same_len, name);
                f.body = "Отключить();".into();
                f
            })
            .collect();
        storage.insert_functions(&same_len).unwrap();
        let names =
            |found: &[FunctionRecord]| found.iter().map(|f| f.name.clone()).collect::<Vec<_>>();
        // Без правила определения в первые пять не попадают.
        let by_rank = storage
            .search_functions_by_rank("Отключить", 5, None)
            .unwrap();
        assert!(
            by_rank.iter().all(|f| f.name != "Отключить"),
            "{:?}",
            names(&by_rank)
        );

        for query in ["Отключить", "отключить", "ОТКЛЮЧИТЬ"] {
            let found = storage.search_functions(query, 5, None).unwrap();
            assert_eq!(found.len(), 5, "{query}");
            assert!(
                found[..3].iter().all(|f| f.name == "Отключить"),
                "{query}: {:?}",
                names(&found)
            );
            assert!(found[3..].iter().all(|f| f.name != "Отключить"), "{query}");
        }
        // Предел больше числа совпадений: каждая функция ровно раз, после точных
        // совпадений — прежний порядок bm25.
        let all = storage.search_functions("отключить", 500, None).unwrap();
        let ids: std::collections::HashSet<_> = all.iter().map(|f| f.id).collect();
        assert_eq!((all.len(), ids.len()), (155, 155));
        let mut rest = names(
            &storage
                .search_functions_by_rank("отключить", 500, None)
                .unwrap(),
        );
        rest.retain(|name| name != "Отключить");
        assert_eq!(names(&all[3..]), rest);
        // Отдельный запрос точных имён: только они, с отбором по пути и пределом.
        let named = storage
            .search_functions_named("отключить", None, 10, "*", &|_| true)
            .unwrap();
        assert_eq!(names(&named), ["Отключить"; 3]);
        let second = named[1].file_id;
        let path = storage.get_path_by_file_id(second).unwrap().unwrap();
        let picked = storage
            .search_functions_named("отключить", None, 1, &path, &|p| p == path)
            .unwrap();
        assert_eq!(
            picked.iter().map(|f| f.file_id).collect::<Vec<_>>(),
            [second]
        );
        // Предел — первые по `id`, и с отбором по пути тоже: обход по имени
        // останавливается, набрав предел.
        let ids = |found: Vec<FunctionRecord>| found.into_iter().map(|f| f.id).collect::<Vec<_>>();
        let all_ids = ids(named.clone());
        assert!(all_ids.windows(2).all(|w| w[0] < w[1]), "{all_ids:?}");
        assert_eq!(
            ids(storage
                .search_functions_named("отключить", None, 2, "*", &|_| true)
                .unwrap()),
            all_ids[..2]
        );
        assert_eq!(
            ids(storage
                .search_functions_named("отключить", None, 1, "*", &|p| p != path)
                .unwrap()),
            all_ids[..1]
        );
        assert_eq!(
            ids(storage
                .search_functions_named("отключить", None, 2, "*", &|p| p != path)
                .unwrap()),
            [all_ids[0], all_ids[2]]
        );
        assert!(storage
            .search_functions_named("Отключить обработчик", None, 10, "*", &|_| { true })
            .unwrap()
            .is_empty());
        assert!(storage
            .search_functions_named("Отключить", Some("bsl"), 10, "*", &|_| true)
            .unwrap()
            .is_empty());
        // Фраза из нескольких слов — прежний порядок bm25.
        let phrase = storage
            .search_functions("Отключить обработчик", 10, None)
            .unwrap();
        let phrase_by_rank = storage
            .search_functions_by_rank("Отключить обработчик", 10, None)
            .unwrap();
        assert_eq!(names(&phrase), names(&phrase_by_rank));
        // Фильтр по языку действует и на точные совпадения (`make_file` пишет `python`).
        assert!(storage
            .search_functions("Отключить", 5, Some("bsl"))
            .unwrap()
            .is_empty());
        let python = storage
            .search_functions("Отключить", 5, Some("python"))
            .unwrap();
        assert!(python[..3].iter().all(|f| f.name == "Отключить"));
    }

    /// Предвыборка ранжирует один полнотекстовый индекс: порядок тот же, что у
    /// запроса с соединением, и при равном `bm25`; строка индекса без записи в
    /// таблице переводит на запрос с соединением.
    #[test]
    fn test_rank_by_fts_matches_join_and_falls_back() {
        let storage = Storage::open_in_memory().unwrap();
        crowd_around(&storage, "Отключить", "Отключить", 3);
        let file_id = storage.upsert_file(&make_file("/src/types.py")).unwrap();
        // Слово только в теле или только в описании: место таких строк задают
        // веса столбцов.
        let mut in_body = make_function(file_id, "Сервис");
        in_body.body = "Отключить(); Отключить(); Отключить(); Отключить();".into();
        let mut in_doc = make_function(file_id, "Служба");
        in_doc.docstring = Some("Отключить отключить отключить".into());
        storage.insert_functions(&[in_body, in_doc]).unwrap();
        let class = |name: &str, docstring: &str, body: &str| ClassRecord {
            id: None,
            file_id,
            path: None,
            name: name.to_string(),
            line_start: 1,
            line_end: 2,
            bases: None,
            docstring: Some(docstring.to_string()),
            body: body.to_string(),
            node_hash: "h".into(),
        };
        let classes = [
            class("SectionB", "", ""),
            class("SectionA", "", ""),
            class("Section", "", ""),
            class("SectionC", "", ""),
            class("Panel", "", "section section section section"),
            class("Board", "section section section", ""),
        ];
        storage.insert_classes(&classes).unwrap();
        let functions =
            |rows: Vec<FunctionRecord>| rows.into_iter().map(|f| f.id).collect::<Vec<_>>();
        let classes = |rows: Vec<ClassRecord>| rows.into_iter().map(|c| c.id).collect::<Vec<_>>();
        let joined = |limit| {
            functions(
                storage
                    .search_functions_ordered("отключить", limit, 0, None, false)
                    .unwrap(),
            )
        };
        for limit in [5, 50, 500] {
            let ranked = functions(
                storage
                    .search_functions_by_rank("отключить", limit, None)
                    .unwrap(),
            );
            assert_eq!(ranked, joined(limit), "{limit}");
            assert_eq!(
                classes(
                    storage
                        .search_classes_by_rank("section", limit, None)
                        .unwrap()
                ),
                classes(
                    storage
                        .search_classes_ordered("section", limit, 0, None, false)
                        .unwrap()
                ),
                "{limit}"
            );
        }
        let first = joined(5)[0].unwrap();
        schema::drop_fts_triggers(&storage.conn).unwrap();
        storage
            .conn
            .execute("DELETE FROM functions WHERE id = ?1", params![first])
            .unwrap();
        let ranked = functions(
            storage
                .search_functions_by_rank("отключить", 5, None)
                .unwrap(),
        );
        assert_eq!(ranked.len(), 5);
        assert!(!ranked.contains(&Some(first)));
        assert_eq!(ranked, joined(5));
    }

    #[test]
    fn test_search_functions_exact_name_with_underscore_and_nfd() {
        // Имя с `_`: токенайзер режет его на два слова, запрос — всё равно одно имя.
        let storage = Storage::open_in_memory().unwrap();
        crowd_around(&storage, "Получить_Данные", "Получить_Данные", 1);
        let by_rank = storage
            .search_functions_by_rank("получить_данные", 5, None)
            .unwrap();
        assert_ne!(by_rank[0].name, "Получить_Данные");
        let found = storage
            .search_functions("получить_данные", 5, None)
            .unwrap();
        assert_eq!(found[0].name, "Получить_Данные");

        // Разложенная форма (NFD, как пишет macOS) в имени и в запросе, любой регистр.
        let nfd = "Настрои\u{306}ка";
        let exact = ExactName::of(nfd).unwrap();
        // Длина имени: от составной формы (9) до разложенной (10).
        assert_eq!(
            (exact.key.as_str(), exact.min_len, exact.max_len),
            ("настройка", 9, 10)
        );
        assert!(ExactName::of("Настройка()").is_none());
        // Имя в NFD: FTS находит его и раньше, теперь оно и первое.
        for (stored, query) in [("Cafe\u{301}", "café"), (nfd, "НАСТРОИ\u{306}КА")] {
            let storage = Storage::open_in_memory().unwrap();
            crowd_around(&storage, stored, stored, 1);
            let names =
                |found: Vec<FunctionRecord>| found.into_iter().map(|f| f.name).collect::<Vec<_>>();
            let by_rank = names(storage.search_functions_by_rank(query, 5, None).unwrap());
            assert!(
                !by_rank.contains(&stored.to_string()),
                "{query:?}: {by_rank:?}"
            );
            let found = names(storage.search_functions(query, 5, None).unwrap());
            assert_eq!(found[0], stored, "{query:?}: {found:?}");
            let named = storage
                .search_functions_named(query, None, 5, "*", &|_| true)
                .unwrap();
            assert_eq!(names(named), [stored], "{query:?}");
        }
    }

    /// План запроса: шаги `EXPLAIN QUERY PLAN` с привязанными параметрами.
    fn query_plan(storage: &Storage, sql: &str, params: impl rusqlite::Params) -> Vec<String> {
        storage
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params, |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// Запросы точных имён не сортируют в SQLite: у популярного имени тысячи
    /// строк, и под кешем соединения пула сортировка уходит во временный файл,
    /// который на базе только для чтения может не открыться. Запрос по файлу идёт
    /// по индексу `file_id`, файлы под началом пути — по индексу пути.
    #[test]
    fn test_named_queries_do_not_sort_in_sqlite() {
        let storage = Storage::open_in_memory().unwrap();
        for (sql, index) in [
            (FUNCTIONS_NAMED_SQL, "COVERING INDEX idx_functions_file"),
            (CLASSES_NAMED_SQL, "COVERING INDEX idx_classes_file"),
        ] {
            let candidates = query_plan(&storage, sql.candidates, params!["name : (\"x\"*)"]);
            let in_scope = query_plan(&storage, sql.in_scope, params!["Documents/Заказ*"]);
            let by_id = query_plan(&storage, sql.by_id, params![1, None::<String>, "x", 1, 1]);
            let by_name = query_plan(
                &storage,
                sql.by_name,
                params!["name : (\"x\"*)", None::<String>, "x", 1, 1],
            );
            for plan in [&candidates, &in_scope, &by_id, &by_name] {
                assert!(
                    plan.iter().all(|step| !step.contains("TEMP B-TREE")),
                    "{plan:?}"
                );
            }
            // Функции файлов под началом пути — только из индексов.
            assert!(
                in_scope.iter().any(|step| step.contains(index))
                    && in_scope
                        .iter()
                        .any(|step| step.contains("idx_files_path (path>? AND path<?)")),
                "{in_scope:?}"
            );
        }
        let files = query_plan(
            &storage,
            "SELECT id, path FROM files WHERE path GLOB ?1 LIMIT ?2",
            params!["Documents/Заказ*", 10],
        );
        assert!(
            files
                .iter()
                .any(|step| step.contains("idx_files_path (path>? AND path<?)")),
            "{files:?}"
        );
    }

    /// Под образцом с буквальным началом путь проверяется по файлам под ним, а не
    /// у каждого кандидата; ответ тот же. Обход останавливается, набрав предел.
    #[test]
    fn test_named_search_scope() {
        let storage = Storage::open_in_memory().unwrap();
        crowd_around(&storage, "Отключить", "Отключить", 3);
        let all = storage
            .search_functions_named("отключить", None, 10, "*", &|_| true)
            .unwrap();
        let target = storage
            .get_path_by_file_id(all[2].file_id)
            .unwrap()
            .unwrap();
        // `keep` и число его вызовов: по файлам под образцом или по кандидатам.
        let run = |glob: &str, language: Option<&str>, want: usize| {
            let calls = std::cell::Cell::new(0);
            let found = storage
                .search_functions_named("отключить", language, want, glob, &|p| {
                    calls.set(calls.get() + 1);
                    p == target
                })
                .unwrap();
            (
                found.into_iter().map(|f| f.id).collect::<Vec<_>>(),
                calls.get(),
            )
        };
        // Полный путь: один файл под образцом, один вызов `keep`.
        assert_eq!(run(&target, None, 5), (vec![all[2].id], 1));
        assert_eq!(run(&target, Some("python"), 5), (vec![all[2].id], 1));
        assert_eq!(run(&target, Some("bsl"), 5), (vec![], 1));
        // Без буквального начала — путь у каждого кандидата с точным именем.
        assert_eq!(run("**/x", None, 5), (vec![all[2].id], 3));
        // Начало пути общее у определений и у соседей, которые зовут имя в теле:
        // ответ — точные имена под образцом, первые по `id`, и только те, чей файл
        // пропускает `keep`.
        let ids = |glob: &str, want: usize, keep: &dyn Fn(&str) -> bool| {
            storage
                .search_functions_named("отключить", None, want, glob, keep)
                .unwrap()
                .into_iter()
                .map(|f| f.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("/src/Отключить*", 2, &|_| true), [all[0].id, all[1].id]);
        assert_eq!(ids("/src/Отключить*", 5, &|p| p == target), [all[2].id]);
        // Каталога нет: ни одного файла, ни одной строки таблицы.
        assert_eq!(run("нет/**", None, 5).0, vec![]);
        // Предел: первые по `id`, остальные кандидаты не проверяются.
        let calls = std::cell::Cell::new(0);
        let found = storage
            .search_functions_named("отключить", None, 1, "*", &|_| {
                calls.set(calls.get() + 1);
                true
            })
            .unwrap();
        assert_eq!((found[0].id, calls.get()), (all[0].id, 1));
    }

    /// Ранжированный поиск под путём даёт те же записи в том же порядке, идёт он от файлов
    /// (буквальное начало образца или мало файлов) или от совпадений.
    #[test]
    fn ranked_search_in_path_keeps_the_order() {
        let storage = Storage::open_in_memory().unwrap();
        crowd_around(&storage, "Отключить", "Отключить", 40);
        let (fts, weights, _) = RankedKind::Functions.parts();
        let all = storage
            .fts_ranked_ids(fts, weights, "отключить", usize::MAX)
            .unwrap();
        let path = |id: i64| {
            let file: i64 = storage
                .conn
                .query_row("SELECT file_id FROM functions WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .unwrap();
            storage.get_path_by_file_id(file).unwrap().unwrap()
        };
        assert!(all.len() > 40, "{}", all.len());
        let seen: std::collections::HashSet<i64> = all.iter().copied().step_by(7).collect();
        let odd = |p: &str| p.chars().filter(char::is_ascii_digit).count() % 2 == 1;
        let nothing = |_: &str| false;
        let near = |p: &str| p.starts_with("/src/ОтключитьСоседи1");
        // Файлов под последним образцом меньше, чем совпадений: отбор идёт по ним.
        let (wide, narrow) = (
            ["/src/**", "**/*"],
            ["/src/ОтключитьСоседи1*", "**/*Соседи1*"],
        );
        type Case<'a> = (&'a dyn Fn(&str) -> bool, [&'a str; 2]);
        let cases: [Case; 4] = [
            (&odd, wide),
            (&|_| true, wide),
            (&nothing, wide),
            (&near, narrow),
        ];
        for (keep, globs) in cases {
            let whole: Vec<i64> = all
                .iter()
                .copied()
                .filter(|id| keep(&path(*id)) && !seen.contains(id))
                .collect();
            for glob in globs {
                for want in [1, 5, 1000] {
                    let (ids, scanned, complete) = storage
                        .ranked_ids_in_path(
                            RankedKind::Functions,
                            "отключить",
                            glob,
                            want,
                            None,
                            &seen,
                            keep,
                        )
                        .unwrap();
                    assert_eq!(ids, whole[..want.min(whole.len())], "{glob} {want}");
                    assert!(complete || ids.len() == want, "{glob} {want}");
                    assert!(scanned <= all.len());
                }
            }
            // Язык проверяется в обеих ветвях.
            let none = storage
                .ranked_ids_in_path(
                    RankedKind::Functions,
                    "отключить",
                    globs[0],
                    5,
                    Some("нет"),
                    &seen,
                    keep,
                )
                .unwrap();
            assert!(none.0.is_empty());
        }
    }

    #[test]
    fn definition_line_reads_the_named_file() {
        let storage = Storage::open_in_memory().unwrap();
        crowd_around(&storage, "Отключить", "Отключить", 3);
        for found in storage.get_function_by_name("Отключить").unwrap() {
            let path = storage.get_path_by_file_id(found.file_id).unwrap().unwrap();
            assert_eq!(
                storage.definition_line("Отключить", &path).unwrap(),
                Some(found.line_start)
            );
        }
        assert_eq!(storage.definition_line("Отключить", "нет").unwrap(), None);
    }

    #[test]
    fn test_stable_path_prefix() {
        for (pattern, prefix) in [
            (
                "Documents/Заказ/Ext/ObjectModule.bsl",
                Some("Documents/Заказ/Ext/ObjectModule.bs"),
            ),
            ("Documents/Заказ/*", Some("Documents/Заказ")),
            ("Documents/З?каз/*", Some("Documents/")),
            ("Documents/[ЗП]аказ/*", Some("Documents")),
            ("Documents/{Заказ,Счёт}/*", Some("Documents")),
            ("Documents\\Заказ", Some("Document")),
            // `й` и `ё` раскладываются: до них и без предыдущего символа.
            ("Catalogs/Настройки/*", Some("Catalogs/Настр")),
            ("Catalogs/Счёт", Some("Catalogs/С")),
            // Комбинирующий знак сам по себе.
            ("dir/cafe\u{301}", Some("dir/caf")),
            // В записи пути `K` бывает знаком кельвина, `;` — греческим знаком вопроса.
            ("src/Kiosk29.bsl", Some("src")),
            ("src/a;b", Some("src/")),
            ("*/Module.bsl", None),
            ("й/x", None),
            ("a", None),
        ] {
            assert_eq!(stable_path_prefix(pattern), prefix, "{pattern}");
        }
    }

    #[test]
    fn test_files_under_glob() {
        let storage = Storage::open_in_memory().unwrap();
        let id = |path: &str| storage.upsert_file(&make_file(path)).unwrap();
        let a = id("dir/a.bsl");
        let b = id("dir/b.bsl");
        let nfd = id("dir/Тестовыи\u{306}.bsl");
        let kelvin = id("src/\u{212A}iosk29.bsl");
        id("other/c.bsl");
        let all = |_: &str| true;
        let ids = |glob: &str, cap: usize, keep: &dyn Fn(&str) -> bool| {
            storage.files_under_glob(glob, cap, keep).unwrap()
        };
        assert_eq!(ids("dir/a.bsl", 10, &all), Some(vec![a]));
        assert_eq!(ids("dir/*", 10, &all), Some(vec![a, b, nfd]));
        assert_eq!(ids("{dir/b.bsl,dir/a.bsl}", 10, &all), Some(vec![a, b]));
        // `keep` решает окончательно: под началом `dir/a.bs` могут быть и другие файлы.
        assert_eq!(ids("dir/*", 10, &|p| p.ends_with("a.bsl")), Some(vec![a]));
        // Путь в индексе в разложенной форме, образец — в составной.
        let nfc = |p: &str| p.nfc().collect::<String>() == "dir/Тестовый.bsl";
        assert_eq!(ids("dir/Тестовый.bsl", 10, &nfc), Some(vec![nfd]));
        // В индексе знак кельвина, в образце обычная `K`.
        let k = |p: &str| p.nfc().collect::<String>() == "src/Kiosk29.bsl";
        assert_eq!(ids("src/Kiosk29.bsl", 10, &k), Some(vec![kelvin]));
        // Каталога нет — пусто; без буквального начала или шире предела — `None`.
        assert_eq!(ids("нет/**", 10, &all), Some(vec![]));
        assert_eq!(ids("**/a.bsl", 10, &all), None);
        assert_eq!(ids("{dir/a.bsl,*/a.bsl}", 10, &all), None);
        assert_eq!(ids("dir/*", 2, &all), None);
        assert_eq!(ids("dir/*", 3, &all), Some(vec![a, b, nfd]));
    }

    #[test]
    fn test_search_classes_puts_exact_name_first() {
        // Как разделы `MasterDataSection*` в выгрузке 1С: слово только в имени,
        // у соседей того же начала bm25 тот же, и при равенстве их записанные
        // раньше строки шли впереди точного имени.
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");
        let file_id = storage.upsert_file(&make_file("/src/types.py")).unwrap();
        let class = |name: &str| ClassRecord {
            id: None,
            file_id,
            path: None,
            name: name.to_string(),
            line_start: 1,
            line_end: 2,
            bases: None,
            docstring: Some("Master data panel".into()),
            body: String::new(),
            node_hash: "h".into(),
        };
        let classes: Vec<ClassRecord> = [
            "SectionCatalogs",
            "SectionProduction",
            "SectionWarehouse",
            "Section",
        ]
        .into_iter()
        .map(class)
        .collect();
        storage.insert_classes(&classes).unwrap();
        let names =
            |found: &[ClassRecord]| found.iter().map(|c| c.name.clone()).collect::<Vec<_>>();

        let by_rank = storage.search_classes_by_rank("section", 3, None).unwrap();
        assert!(
            by_rank.iter().all(|c| c.name != "Section"),
            "{:?}",
            names(&by_rank)
        );
        let found = storage.search_classes("section", 3, None).unwrap();
        assert_eq!(found[0].name, "Section", "{:?}", names(&found));
        // Ветка с фильтром языка (`make_file` пишет `python`).
        let python = storage
            .search_classes("section", 3, Some("python"))
            .unwrap();
        assert_eq!(python[0].name, "Section", "{:?}", names(&python));
        let named = storage
            .search_classes_named("SECTION", Some("python"), 5, "*", &|_| true)
            .unwrap();
        assert_eq!(names(&named), ["Section"]);
    }

    #[test]
    fn test_get_class_ci_fallback_cyrillic() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");
        let file_id = storage.upsert_file(&make_file("/src/types.py")).unwrap();
        storage
            .insert_classes(&[ClassRecord {
                id: None,
                file_id,
                path: None,
                name: "ОписаниеОперации".into(),
                line_start: 1,
                line_end: 5,
                bases: None,
                docstring: Some("Класс описания операции".into()),
                body: "class ОписаниеОперации: pass".into(),
                node_hash: "hc1".into(),
            }])
            .unwrap();

        assert!(
            storage
                .get_class_by_name("описаниеоперации")
                .unwrap()
                .is_empty(),
            "точный поиск класса регистрозависим",
        );
        let ci = storage.get_class_by_name_ci("описаниеоперации").unwrap();
        assert_eq!(ci.len(), 1, "ci-fallback класса находит по имени");
        assert_eq!(ci[0].name, "ОписаниеОперации");
    }

    #[test]
    fn test_suggest_function_names_typo() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");
        let file_id = storage.upsert_file(&make_file("/src/Module.bsl")).unwrap();
        storage
            .insert_functions(&[
                make_function(file_id, "ЗаполнитьЖурналОперацийМаксимо"),
                make_function(file_id, "УстановитьФлагПодтверждения"),
            ])
            .unwrap();

        // Опечатка в хвосте слова (…Операции вместо …Операций…): FTS-токен
        // целиком не совпадает, спасает префикс-LIKE.
        let sugg = storage
            .suggest_function_names("ЗаполнитьЖурналОперации", 5)
            .unwrap();
        assert!(
            sugg.contains(&"ЗаполнитьЖурналОперацийМаксимо".to_string()),
            "did_you_mean должен предложить настоящее имя, получили: {:?}",
            sugg,
        );
        assert!(
            !sugg.contains(&"УстановитьФлагПодтверждения".to_string()),
            "постороннее имя не должно попадать в подсказки: {:?}",
            sugg,
        );
        // Запрос в нижнем регистре с опечаткой — ловится регистровым
        // вариантом префикса (LIKE кириллицу не фолдит).
        let sugg_lower = storage
            .suggest_function_names("заполнитьжурналоперации", 5)
            .unwrap();
        assert!(
            sugg_lower.contains(&"ЗаполнитьЖурналОперацийМаксимо".to_string()),
            "lowercase-запрос с опечаткой должен давать подсказку: {:?}",
            sugg_lower,
        );
        // Мусорный запрос — без подсказок.
        let none = storage
            .suggest_function_names("qqqzzzневедомое", 5)
            .unwrap();
        assert!(
            none.is_empty(),
            "мусорный запрос не должен давать подсказок: {:?}",
            none
        );
    }

    #[test]
    fn test_suggest_class_names_typo() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");
        let file_id = storage.upsert_file(&make_file("/src/types.py")).unwrap();
        storage
            .insert_classes(&[ClassRecord {
                id: None,
                file_id,
                path: None,
                name: "ОписаниеОперации".into(),
                line_start: 1,
                line_end: 5,
                bases: None,
                docstring: None,
                body: "class ОписаниеОперации: pass".into(),
                node_hash: "hc1".into(),
            }])
            .unwrap();

        let sugg = storage.suggest_class_names("ОписаниеОперацци", 5).unwrap();
        assert!(
            sugg.contains(&"ОписаниеОперации".to_string()),
            "did_you_mean класса должен предложить настоящее имя: {:?}",
            sugg,
        );
    }

    #[test]
    fn test_cascade_delete() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");

        let file_id = storage.upsert_file(&make_file("/src/cascade.py")).unwrap();
        storage
            .insert_functions(&[make_function(file_id, "foo")])
            .unwrap();
        storage
            .insert_classes(&[ClassRecord {
                id: None,
                file_id,
                path: None,
                name: "Bar".into(),
                line_start: 1,
                line_end: 5,
                bases: None,
                docstring: None,
                body: "class Bar: pass".into(),
                node_hash: "h".into(),
            }])
            .unwrap();

        // Удаляем файл — ожидаем каскадное удаление
        storage.delete_file(file_id).unwrap();

        let funcs = storage.get_function_by_name("foo").unwrap();
        assert!(funcs.is_empty(), "функции должны быть удалены каскадно");

        let classes = storage.get_class_by_name("Bar").unwrap();
        assert!(classes.is_empty(), "классы должны быть удалены каскадно");
    }

    /// Регресс S-1: исчезновение КАТАЛОГА. Записи для самого каталога в `files`
    /// нет, поэтому точечное удаление по его пути ничего не находило — файлы
    /// внутри оставались фантомами в выдаче до полной переиндексации.
    #[test]
    fn delete_files_under_prefix_убирает_поддерево_и_не_задевает_соседей() {
        let storage = Storage::open_in_memory().unwrap();
        for p in [
            "src/dirA/a1.py",
            "src/dirA/nested/a2.py",
            "src/dirA_renamed/a1.py",
            "src/dirB/b1.py",
            "src/dirA.py",
        ] {
            storage.upsert_file(&make_file(p)).unwrap();
        }

        let removed = storage.delete_files_under_prefix("src/dirA").unwrap();
        assert_eq!(
            removed, 2,
            "каталог src/dirA удаляется целиком, включая вложенный"
        );

        let left: Vec<String> = storage
            .get_all_files()
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert!(
            left.contains(&"src/dirA_renamed/a1.py".to_string()),
            "каталог с похожим началом имени не тронут: {left:?}"
        );
        assert!(
            left.contains(&"src/dirB/b1.py".to_string()),
            "чужой каталог не тронут: {left:?}"
        );
        assert!(
            left.contains(&"src/dirA.py".to_string()),
            "файл с совпадающим началом имени не тронут: {left:?}"
        );
        assert!(
            !left.iter().any(|p| p.starts_with("src/dirA/")),
            "поддерево удалено полностью: {left:?}"
        );
    }

    /// Подчёркивание — шаблонный символ для `LIKE`. Сравнение префикса должно
    /// быть точным, иначе снесётся соседний каталог с другим символом на его месте.
    #[test]
    fn delete_files_under_prefix_не_трактует_подчёркивание_как_шаблон() {
        let storage = Storage::open_in_memory().unwrap();
        storage.upsert_file(&make_file("my_dir/x.py")).unwrap();
        storage.upsert_file(&make_file("myXdir/y.py")).unwrap();

        let removed = storage.delete_files_under_prefix("my_dir").unwrap();
        assert_eq!(removed, 1, "удалён только каталог с точным именем");

        let left: Vec<String> = storage
            .get_all_files()
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(left, vec!["myXdir/y.py".to_string()]);
    }

    #[test]
    fn test_find_symbol() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");

        let file_id = storage.upsert_file(&make_file("/src/symbols.py")).unwrap();
        storage
            .insert_functions(&[make_function(file_id, "compute")])
            .unwrap();
        storage
            .insert_variables(&[VariableRecord {
                id: None,
                file_id,
                name: "compute".into(),
                value: Some("42".into()),
                line: 5,
            }])
            .unwrap();

        let result = storage.find_symbol("compute", None).expect("find_symbol");
        assert_eq!(result.functions.len(), 1, "должна найтись 1 функция");
        assert_eq!(result.variables.len(), 1, "должна найтись 1 переменная");
        assert!(result.classes.is_empty());
        assert!(result.imports.is_empty());
    }

    /// Продолжение из набора репозиториев листает список одной базы: порядок строк
    /// обязан совпадать, даже когда файлы записаны не по алфавиту.
    #[test]
    fn limited_symbol_search_keeps_the_order_of_the_full_one() {
        let storage = Storage::open_in_memory().unwrap();
        for path in ["/z.py", "/a.py", "/m.py"] {
            let file_id = storage.upsert_file(&make_file(path)).unwrap();
            storage
                .insert_functions(&[make_function(file_id, "compute")])
                .unwrap();
        }
        let ids = |found: SymbolSearchResult| -> Vec<_> {
            found.functions.into_iter().map(|f| f.id).collect()
        };
        let full = ids(storage.find_symbol("compute", None).unwrap());
        let limited = |limit| {
            ids(storage
                .find_symbol_limited("compute", None, None, limit)
                .unwrap())
        };
        assert_eq!(limited(10), full);
        assert_eq!(limited(2), full[..2]);
    }

    /// Другие написания имени отбираются по языку и пути до общего лимита.
    #[test]
    fn test_get_variables_by_name_ci_returns_every_spelling() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/Module.bsl", "bsl", 3))
            .unwrap();
        let variable = |name: &str, line| VariableRecord {
            id: None,
            file_id,
            name: name.to_string(),
            value: None,
            line,
        };
        let page_id = storage
            .upsert_file(&make_file_full("/Help/index.html", "html", 4))
            .unwrap();
        storage
            .insert_variables(&[
                variable("КэшЗначений", 1),
                variable("кэшзначений", 2),
                variable("КэшЗначенийФормы", 3),
                variable("Kэш", 5),
                variable("İz", 6),
                variable("[Кэш", 7),
                VariableRecord {
                    file_id: page_id,
                    ..variable("кэшЗначений", 4)
                },
            ])
            .unwrap();

        let lines = |name, path_matches: fn(&str) -> bool, limit| {
            let (records, cancelled) = storage
                .find_variable_case_variants(name, false, path_matches, limit)
                .unwrap();
            assert!(!cancelled);
            let mut lines: Vec<usize> = records.iter().map(|v| v.line).collect();
            lines.sort_unstable();
            lines
        };
        assert_eq!(lines("КЭШЗНАЧЕНИЙ", |_| true, usize::MAX), [1, 2]);
        assert_eq!(lines("КэшЗначений", |_| true, usize::MAX), [2]);
        assert_eq!(lines("КЭШЗНАЧЕНИЙ", |path| path == "/Module.bsl", 1), [1]);
        assert!(lines("КЭШЗНАЧЕНИЙ", |path| path.ends_with(".html"), 1).is_empty());
        assert!(lines("КЭШЗНАЧЕНИЙ", |_| true, 0).is_empty());
        assert_eq!(lines("KЭШ", |_| true, usize::MAX), [5]);
        assert_eq!(lines("i\u{307}Z", |_| true, usize::MAX), [6]);
        assert_eq!(lines("[кэш", |_| true, usize::MAX), [7]);
        assert!(storage
            .find_symbol("кэшЗначений", Some("bsl"))
            .unwrap()
            .variables
            .is_empty());
    }

    /// Перехват расширения (`&Вместо("…")`) записан в `override_type` и
    /// `override_target`, и каждый путь чтения функции обязан его вернуть.
    /// Список столбцов SELECT и разбор строки расходились: запросы отдавали
    /// двенадцать столбцов, тринадцатый и четырнадцатый читались как «нет».
    #[test]
    fn test_function_override_survives_every_read_path() {
        let storage = Storage::open_in_memory().unwrap();
        let path = "/Ext/ObjectModule.bsl";
        let name = "Расш_УстановитьВидимостьПолей";
        let file_id = storage
            .upsert_file(&make_file_full(path, "bsl", 10))
            .unwrap();
        storage
            .insert_functions(&[FunctionRecord {
                override_type: Some("Вместо".to_string()),
                override_target: Some("УстановитьВидимостьПолей".to_string()),
                ..make_function(file_id, name)
            }])
            .unwrap();

        let check = |read_path: &str, found: Vec<FunctionRecord>| {
            assert_eq!(found.len(), 1, "{read_path}: функция не найдена");
            assert_eq!(
                found[0].override_type.as_deref(),
                Some("Вместо"),
                "{read_path}: override_type"
            );
            assert_eq!(
                found[0].override_target.as_deref(),
                Some("УстановитьВидимостьПолей"),
                "{read_path}: override_target"
            );
        };
        // «й» двумя знаками (NFD) — точное сравнение не находит имя, работает
        // запасной запрос с нормализацией.
        let decomposed: String = name.nfd().collect();
        assert_ne!(decomposed, name);

        check(
            "search_functions",
            storage.search_functions(name, 10, None).unwrap(),
        );
        check(
            "search_functions(language)",
            storage.search_functions(name, 10, Some("bsl")).unwrap(),
        );
        check(
            "get_function_by_name",
            storage.get_function_by_name(name).unwrap(),
        );
        check(
            "get_function_by_name(NFD)",
            storage.get_function_by_name(&decomposed).unwrap(),
        );
        check(
            "get_function_by_name_ci",
            storage
                .get_function_by_name_ci(&name.to_lowercase())
                .unwrap(),
        );
        check(
            "find_symbol",
            storage.find_symbol(name, None).unwrap().functions,
        );
        check(
            "find_symbol(language)",
            storage.find_symbol(name, Some("bsl")).unwrap().functions,
        );
        // Тело здесь подменено пустой строкой в самом запросе: список столбцов
        // тот же, из базы не читается только оно.
        let limited = storage
            .find_symbol_limited(name, None, None, 10)
            .unwrap()
            .functions;
        assert!(limited.iter().all(|f| f.body.is_empty()));
        check("find_symbol_limited", limited);
        check(
            "get_file_summary",
            storage.get_file_summary(path).unwrap().unwrap().functions,
        );
    }

    #[test]
    fn test_stats() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");

        // Пустая база
        let stats = storage.get_stats().expect("get_stats");
        assert_eq!(stats.total_files, 0);

        let file_id = storage.upsert_file(&make_file("/src/stats.py")).unwrap();
        storage
            .insert_functions(&[make_function(file_id, "f1"), make_function(file_id, "f2")])
            .unwrap();
        storage
            .insert_calls(&[CallRecord {
                id: None,
                file_id,
                caller: "f1".into(),
                callee: "f2".into(),
                line: 5,
            }])
            .unwrap();

        let stats = storage.get_stats().expect("get_stats после вставки");
        assert_eq!(stats.total_files, 1);
        assert_eq!(stats.total_functions, 2);
        assert_eq!(stats.total_calls, 1);
    }

    // ── find_call_path / get_call_tree (универсальный граф вызовов) ──────────

    /// Вставить рёбра графа вызовов в один файл.
    /// Узел обхода «любая функция с этим именем».
    fn any(name: &str) -> CallNode {
        (name.to_string(), None)
    }

    fn seed_calls(storage: &Storage, file_id: i64, edges: &[(&str, &str)]) {
        let calls: Vec<CallRecord> = edges
            .iter()
            .enumerate()
            .map(|(i, (caller, callee))| CallRecord {
                id: None,
                file_id,
                caller: (*caller).to_string(),
                callee: (*callee).to_string(),
                line: i + 1,
            })
            .collect();
        storage.insert_calls(&calls).unwrap();
    }

    /// Фильтр по пути файла-ИСТОЧНИКА вызова (issue #22): у одноимённых
    /// методов (`Dispose`, `RunAsync`) вызовы разных файлов различаются только
    /// путём, и без фильтра они слиты в один список.
    #[test]
    fn callers_and_callees_filter_by_source_path() {
        let storage = Storage::open_in_memory().unwrap();
        let a = storage.upsert_file(&make_file("/src/a.py")).unwrap();
        let b = storage.upsert_file(&make_file("/src/nested/b.py")).unwrap();
        seed_calls(&storage, a, &[("RunAsync", "Dispose")]);
        seed_calls(&storage, b, &[("RunAsync", "Dispose")]);

        // Без фильтра — оба ребра.
        assert_eq!(storage.get_callers("Dispose", None).unwrap().len(), 2);
        // Ровно один файл.
        assert_eq!(
            storage
                .get_callers_filtered("Dispose", None, Some("/src/a.py"))
                .unwrap()
                .len(),
            1
        );
        // Glob: `*` в SQLite GLOB матчит и `/`, поэтому вложенный файл
        // находится по хвосту имени.
        assert_eq!(
            storage
                .get_callers_filtered("Dispose", None, Some("*b.py"))
                .unwrap()
                .len(),
            1
        );
        assert!(storage
            .get_callers_filtered("Dispose", None, Some("*нет*"))
            .unwrap()
            .is_empty());
        // Зеркало — по вызывающему.
        assert_eq!(
            storage
                .get_callees_filtered("RunAsync", None, Some("*a.py"))
                .unwrap()
                .len(),
            1
        );
        // Язык и путь складываются: чужой язык отсекает всё.
        assert!(storage
            .get_callers_filtered("Dispose", Some("rust"), Some("*a.py"))
            .unwrap()
            .is_empty());
        assert_eq!(
            storage
                .get_callers_filtered("Dispose", Some("python"), Some("*a.py"))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn find_call_path_direct_and_two_hops() {
        let storage = Storage::open_in_memory().unwrap();
        let fid = storage.upsert_file(&make_file("/g.py")).unwrap();
        seed_calls(&storage, fid, &[("A", "B"), ("B", "C")]);

        // Прямое ребро A→B.
        let direct = storage
            .find_call_path(&any("A"), &any("B"), 3, None)
            .unwrap()
            .path
            .expect("путь A→B");
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].caller, "A");
        assert_eq!(direct[0].callee, "B");

        // Два прыжка A→B→C.
        let two = storage
            .find_call_path(&any("A"), &any("C"), 3, None)
            .unwrap()
            .path
            .expect("путь A→C");
        assert_eq!(two.len(), 2);
        assert_eq!(two[1].callee, "C");
    }

    #[test]
    fn find_call_path_marks_depth_exhausted() {
        // «Пути нет» и «не досмотрели» — разные ответы. Цепочка A→B→C при
        // max_depth=1 не находится, но обход упёрся в границу глубины: без
        // признака вызывающая сторона утверждала бы, что связи не существует.
        let storage = Storage::open_in_memory().unwrap();
        let fid = storage.upsert_file(&make_file("/g.py")).unwrap();
        seed_calls(&storage, fid, &[("A", "B"), ("B", "C")]);

        let shallow = storage
            .find_call_path(&any("A"), &any("C"), 1, None)
            .unwrap();
        assert!(shallow.path.is_none());
        assert!(
            shallow.depth_exhausted,
            "обход остановился на границе глубины"
        );
        assert!(!shallow.nodes_capped);

        // Глубины хватило — путь найден, признака нехватки нет.
        let deep = storage
            .find_call_path(&any("A"), &any("C"), 3, None)
            .unwrap();
        assert!(deep.path.is_some());
        assert!(!deep.depth_exhausted);

        // Достижимый подграф исчерпан целиком: цели нет и обход не обрывался.
        let absent = storage
            .find_call_path(&any("A"), &any("НетТакого"), 5, None)
            .unwrap();
        assert!(absent.path.is_none());
        assert!(
            !absent.depth_exhausted,
            "все узлы развёрнуты в пределах глубины"
        );
        assert!(!absent.nodes_capped);
    }

    #[test]
    fn find_call_path_none_and_respects_depth() {
        let storage = Storage::open_in_memory().unwrap();
        // Пустая база — пути нет.
        assert!(storage
            .find_call_path(&any("A"), &any("B"), 5, None)
            .unwrap()
            .path
            .is_none());

        let fid = storage.upsert_file(&make_file("/g.py")).unwrap();
        seed_calls(&storage, fid, &[("A", "B"), ("B", "C"), ("C", "D")]);

        // A→D длиной 3: при max_depth=2 не должен найтись.
        assert!(storage
            .find_call_path(&any("A"), &any("D"), 2, None)
            .unwrap()
            .path
            .is_none());
        // При max_depth=3 — путь из 3 рёбер.
        assert_eq!(
            storage
                .find_call_path(&any("A"), &any("D"), 3, None)
                .unwrap()
                .path
                .unwrap()
                .len(),
            3
        );
    }

    /// Обход не идёт глубже десяти вызовов, сколько бы ни попросили.
    #[test]
    fn find_call_path_depth_has_a_ceiling() {
        let storage = Storage::open_in_memory().unwrap();
        let fid = storage.upsert_file(&make_file("/g.py")).unwrap();
        let names: Vec<String> = (0..=11).map(|i| format!("f{i}")).collect();
        let edges: Vec<(&str, &str)> = names.windows(2).map(|w| (&*w[0], &*w[1])).collect();
        seed_calls(&storage, fid, &edges);
        let to = |name: &str| {
            storage
                .find_call_path(&any("f0"), &any(name), 50, None)
                .unwrap()
        };
        assert_eq!(to("f10").path.unwrap().len(), 10);
        let beyond = to("f11");
        assert!(beyond.path.is_none());
        assert!(beyond.depth_exhausted);
    }

    #[test]
    fn find_call_path_self_requires_existing_symbol() {
        let storage = Storage::open_in_memory().unwrap();
        let fid = storage.upsert_file(&make_file("/g.py")).unwrap();
        seed_calls(&storage, fid, &[("A", "B")]);

        // Символ есть в графе — путь к самому себе пустой, но найден
        let a = storage
            .find_call_path(&any("A"), &any("A"), 5, None)
            .unwrap()
            .path;
        assert!(
            a.as_ref().is_some_and(|chain| chain.is_empty()),
            "A вызывает B, путь A→A — найден и пуст"
        );
        // Вызываемый символ тоже считается известным
        assert!(storage
            .find_call_path(&any("B"), &any("B"), 5, None)
            .unwrap()
            .path
            .is_some());

        // Выдуманного символа в репозитории нет — пути быть не может
        assert!(
            storage
                .find_call_path(&any("НетТакого"), &any("НетТакого"), 5, None)
                .unwrap()
                .path
                .is_none(),
            "find_path не должен подтверждать путь для несуществующего символа"
        );
    }

    #[test]
    fn find_call_path_self_respects_language_filter() {
        let storage = Storage::open_in_memory().unwrap();
        let py = storage.upsert_file(&make_file("/a.py")).unwrap();
        seed_calls(&storage, py, &[("A", "B")]);

        assert!(storage
            .find_call_path(&any("A"), &any("A"), 5, Some("python"))
            .unwrap()
            .path
            .is_some());
        // Того же символа в rust-файлах нет — путь к самому себе не подтверждаем
        assert!(storage
            .find_call_path(&any("A"), &any("A"), 5, Some("rust"))
            .unwrap()
            .path
            .is_none());
    }

    #[test]
    fn find_call_path_language_filter() {
        let storage = Storage::open_in_memory().unwrap();
        let py = storage.upsert_file(&make_file("/a.py")).unwrap();
        let rs = storage
            .upsert_file(&make_file_full("/a.rs", "rust", 10))
            .unwrap();
        seed_calls(&storage, py, &[("A", "B")]);
        seed_calls(&storage, rs, &[("X", "Y")]);

        // Python-ребро A→B отфильтровано при language=rust.
        assert!(storage
            .find_call_path(&any("A"), &any("B"), 3, Some("rust"))
            .unwrap()
            .path
            .is_none());
        assert!(storage
            .find_call_path(&any("A"), &any("B"), 3, Some("python"))
            .unwrap()
            .path
            .is_some());
        assert!(storage
            .find_call_path(&any("X"), &any("Y"), 3, Some("rust"))
            .unwrap()
            .path
            .is_some());
    }

    #[test]
    fn find_call_path_with_follows_bound_call() {
        // Вызов `Объект.Б` из `А` граф привязал к процедуре `Б` в другом файле:
        // без привязки BFS по точному имени такого пути не видит.
        let storage = Storage::open_in_memory().unwrap();
        let fa = storage.upsert_file(&make_file("/a.bsl")).unwrap();
        let fb = storage.upsert_file(&make_file("/b.bsl")).unwrap();
        seed_calls(&storage, fa, &[("А", "Объект.Б")]);
        seed_calls(&storage, fb, &[("Б", "В")]);
        let bind = |site: &CallSite<'_>, _: bool| {
            Ok(match (site.caller, site.callee) {
                ("А", "Объект.Б") => CallStep::Definition("Б".into(), fb, true),
                (_, callee) if callee.contains('.') => CallStep::Leaf,
                _ => CallStep::Name,
            })
        };

        let callers = || -> Result<DirectCallers> { unreachable!("путь короткий") };

        // `Объект.Б` ≠ `Б` — без привязки пути нет.
        assert!(storage
            .find_call_path(&any("А"), &any("Б"), 3, None)
            .unwrap()
            .path
            .is_none());

        let one = storage
            .find_call_path_with(&any("А"), &any("Б"), 3, None, &bind, &callers)
            .unwrap()
            .path
            .expect("путь А→Б по привязке");
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].caller, "А");
        assert_eq!(one[0].callee, "Объект.Б", "в ответе — вызов как записан");
        assert_eq!(one[0].callee_path.as_deref(), Some("/b.bsl"));

        // Дальше от привязанного `Б` обход идёт обычным ребром.
        let two = storage
            .find_call_path_with(&any("А"), &any("В"), 3, None, &bind, &callers)
            .unwrap()
            .path
            .expect("путь А→В через привязанного Б");
        assert_eq!(two.len(), 2);
        assert_eq!(two[1].caller, "Б");
        assert_eq!(two[1].callee, "В");
    }

    /// Длинный обход со списком вызывателей цели отвечает то же, что и без него.
    #[test]
    fn find_call_path_uses_direct_callers_of_the_goal() {
        let storage = Storage::open_in_memory().unwrap();
        let fid = storage.upsert_file(&make_file("/g.py")).unwrap();
        // Широкий веер: цель — за двумя последними узлами, `Дальняя` ещё глубже.
        let names: Vec<String> = (0..600).map(|i| format!("Узел{i}")).collect();
        let mut edges: Vec<(&str, &str)> = names.iter().map(|n| ("Корень", n.as_str())).collect();
        edges.extend(names.iter().map(|n| (n.as_str(), "Лист")));
        edges.extend([("Узел598", "Мост"), ("Узел599", "Цель"), ("Мост", "Цель")]);
        edges.extend([("Цель", "Дальняя"), ("Никто", "Сирота")]);
        seed_calls(&storage, fid, &edges);
        let run = |to: &str, depth| {
            let found = storage.find_call_path(&any("Корень"), &any(to), depth, None);
            let found = found.unwrap();
            (found.path.map(|p| p.len()), found.depth_exhausted)
        };
        assert_eq!(run("Цель", 5), (Some(2), false));
        assert_eq!(run("Дальняя", 5).0, Some(3));
        assert_eq!(run("Дальняя", 3).0, Some(3));
        assert_eq!(run("Дальняя", 2), (None, true));
        assert_eq!(run("Сирота", 5).0, None);
        // Корня никто не вызывает — глубина ни при чём.
        let up = storage.find_call_path(&any("Корень"), &any("Никто"), 2, None);
        let up = up.unwrap();
        assert!(up.path.is_none() && !up.depth_exhausted);
    }

    #[test]
    fn receiver_is_looked_up_in_the_source_line() {
        let source = "save()\ndb.save()\nx = save(db . save())\nautosave()\nA::save(p->save())\n";
        for (line, bare) in [(1, true), (2, false), (3, false), (4, false), (5, false)] {
            assert_eq!(called_without_receiver(Some(source), line, "save"), bare);
        }
        for (source, line) in [(Some(source), 6), (Some(source), 0), (None, 1)] {
            assert!(!called_without_receiver(source, line, "save"));
        }
    }

    #[test]
    fn call_tree_walk_up_adds_extra_callers() {
        // Вверх по дереву: к точному `calls.callee = "Б"` добавляются вызовы с
        // приёмником (`А → Объект.Б`), которые отдаёт extra_callers.
        let storage = Storage::open_in_memory().unwrap();
        let fid = storage.upsert_file(&make_file("/t.py")).unwrap();
        seed_calls(&storage, fid, &[("Г", "Б")]);
        let extra = |name: &str, _: Option<i64>| -> Vec<CallRecord> {
            if name == "Б" {
                // `id` заведомо не совпадает с rowid вставленных вызовов,
                // иначе запись отсеялась бы как дубль.
                vec![CallRecord {
                    id: Some(999),
                    file_id: fid,
                    caller: "А".into(),
                    callee: "Объект.Б".into(),
                    line: 9,
                }]
            } else {
                Vec::new()
            }
        };

        let (edges, trunc) = storage
            .call_tree_walk("Б", false, 1, 100, &extra, &|_, _, _, _| Vec::new())
            .unwrap();
        assert!(!trunc);
        assert_eq!(edges.len(), 2, "точный вызыватель + вызов с квалификатором");
        assert!(edges
            .iter()
            .any(|e| e.caller == "А" && e.callee == "Б" && e.depth == 1));
        assert!(edges
            .iter()
            .any(|e| e.caller == "Г" && e.callee == "Б" && e.depth == 1));
        assert!(
            edges.iter().all(|e| e.callee == "Б"),
            "узлы дерева — имена процедур"
        );
    }

    #[test]
    fn call_tree_walk_down_uses_bound_name() {
        // Вниз вызов с приёмником разворачивается процедурой, к которой его
        // привязал bind; без привязки узел остаётся записью как есть.
        let storage = Storage::open_in_memory().unwrap();
        let fa = storage.upsert_file(&make_file("/a.bsl")).unwrap();
        let fb = storage.upsert_file(&make_file("/b.bsl")).unwrap();
        seed_calls(&storage, fa, &[("А", "Объект.Б")]);
        seed_calls(&storage, fb, &[("Б", "В")]);
        let bind = |_: i64, caller: &str, callee: &str, _: i64| -> Vec<CallTarget> {
            let bound = caller == "А" && callee == "Объект.Б";
            bound
                .then(|| ("Б".to_string(), "/b.bsl".to_string()))
                .into_iter()
                .collect()
        };
        let no_extra = |_: &str, _: Option<i64>| -> Vec<CallRecord> { Vec::new() };

        let (edges, _) = storage
            .call_tree_walk("А", true, 2, 100, &no_extra, &bind)
            .unwrap();
        assert_eq!(edges.len(), 2);
        assert!(edges
            .iter()
            .any(|e| e.caller == "А" && e.callee == "Б" && e.depth == 1));
        assert!(edges
            .iter()
            .any(|e| e.caller == "Б" && e.callee == "В" && e.depth == 2));

        let (raw, _) = storage
            .call_tree_walk("А", true, 2, 100, &no_extra, &|_, _, _, _| Vec::new())
            .unwrap();
        assert_eq!(
            raw.len(),
            1,
            "без привязки вызов с приёмником не разворачивается"
        );
        assert_eq!(raw[0].caller, "А");
        assert_eq!(raw[0].callee, "Объект.Б");
    }

    /// Одноимённые процедуры разных файлов — разные узлы (#151).
    #[test]
    fn call_tree_walk_keeps_namesakes_apart() {
        let storage = Storage::open_in_memory().unwrap();
        let [start, goods, namesake] = ["/start.bsl", "/goods.bsl", "/namesake.bsl"]
            .map(|path| storage.upsert_file(&make_file(path)).unwrap());
        seed_calls(
            &storage,
            start,
            &[("Main", "Goods.Fill"), ("Main", "Close")],
        );
        seed_calls(&storage, goods, &[("Fill", "Load"), ("Load", "Main")]);
        seed_calls(&storage, namesake, &[("Fill", "Чужой"), ("Close", "Чужой")]);
        for (file, name) in [
            (goods, "Fill"),
            (goods, "Load"),
            (namesake, "Fill"),
            (namesake, "Close"),
        ] {
            storage
                .insert_functions(&[make_function(file, name)])
                .unwrap();
        }
        let bind = |_: i64, _: &str, callee: &str, _: i64| match callee {
            "Goods.Fill" => vec![("Fill".to_string(), "/goods.bsl".to_string())],
            "Main" => vec![("Main".to_string(), "/start.bsl".to_string())],
            _ => Vec::new(),
        };
        let none = |_: &str, _: Option<i64>| Vec::new();
        let (edges, _) = storage
            .call_tree_walk("Main", true, 10, 100, &none, &bind)
            .unwrap();
        let got: Vec<_> = edges
            .iter()
            .map(|e| {
                (
                    e.depth,
                    e.caller.as_str(),
                    e.callee.as_str(),
                    e.callee_path.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (1, "Main", "Close", None),
                (1, "Main", "Fill", Some("/goods.bsl")),
                (2, "Fill", "Load", None),
                (3, "Load", "Main", Some("/start.bsl")),
            ],
            "вызов без адреса — лист, корень повторно не раскрывается"
        );

        // Вверх дальше корня спрашиваются вызывающие конкретного определения.
        let asked = std::cell::RefCell::new(Vec::new());
        let callers = |name: &str, file: Option<i64>| {
            asked.borrow_mut().push((name.to_string(), file));
            Vec::new()
        };
        storage
            .call_tree_walk("Load", false, 3, 100, &callers, &bind)
            .unwrap();
        assert_eq!(
            *asked.borrow(),
            [
                ("Load".to_string(), None),
                ("Fill".to_string(), Some(goods))
            ]
        );
    }

    #[test]
    fn get_call_tree_down_levels() {
        let storage = Storage::open_in_memory().unwrap();
        let fid = storage.upsert_file(&make_file("/t.py")).unwrap();
        // A→B, A→C, B→D.
        seed_calls(&storage, fid, &[("A", "B"), ("A", "C"), ("B", "D")]);

        let (edges, trunc) = storage.get_call_tree("A", true, 3, 100, None).unwrap();
        assert!(!trunc);
        assert_eq!(edges.len(), 3);
        let ab = edges
            .iter()
            .find(|e| e.caller == "A" && e.callee == "B")
            .unwrap();
        assert_eq!(ab.depth, 1);
        let bd = edges
            .iter()
            .find(|e| e.caller == "B" && e.callee == "D")
            .unwrap();
        assert_eq!(bd.depth, 2);
    }

    #[test]
    fn get_call_tree_up_direction() {
        let storage = Storage::open_in_memory().unwrap();
        let fid = storage.upsert_file(&make_file("/t.py")).unwrap();
        // A→B, B→D: кто вызывает D — B (d1), A (d2, через B).
        seed_calls(&storage, fid, &[("A", "B"), ("B", "D")]);

        let (edges, _) = storage.get_call_tree("D", false, 3, 100, None).unwrap();
        assert!(edges
            .iter()
            .any(|e| e.caller == "B" && e.callee == "D" && e.depth == 1));
        assert!(edges
            .iter()
            .any(|e| e.caller == "A" && e.callee == "B" && e.depth == 2));
    }

    #[test]
    fn get_call_tree_truncates_at_max_nodes() {
        let storage = Storage::open_in_memory().unwrap();
        let fid = storage.upsert_file(&make_file("/t.py")).unwrap();
        let edges_in: Vec<(&str, &str)> = vec![
            ("A", "B0"),
            ("A", "B1"),
            ("A", "B2"),
            ("A", "B3"),
            ("A", "B4"),
            ("A", "B5"),
            ("A", "B6"),
            ("A", "B7"),
            ("A", "B8"),
            ("A", "B9"),
        ];
        seed_calls(&storage, fid, &edges_in);

        let (edges, trunc) = storage.get_call_tree("A", true, 2, 5, None).unwrap();
        assert!(trunc, "10 рёбер при max_nodes=5 → truncated");
        assert_eq!(edges.len(), 5);
    }

    #[test]
    fn test_language_filter() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");

        // Python-файл
        let py_id = storage.upsert_file(&make_file("/src/algo.py")).unwrap();
        // Rust-файл
        let rs_rec = FileRecord {
            id: None,
            path: "/src/main.rs".to_string(),
            content_hash: "rustHash".to_string(),
            language: "rust".to_string(),
            lines_total: 50,
            indexed_at: "2026-01-01T00:00:00".to_string(),
            mtime: None,
            file_size: None,
        };
        let rs_id = storage.upsert_file(&rs_rec).unwrap();

        // Вставляем функции в оба файла
        storage
            .insert_functions(&[make_function(py_id, "py_func")])
            .unwrap();
        storage
            .insert_functions(&[make_function(rs_id, "rs_func")])
            .unwrap();

        // Без фильтра — обе функции
        let all = storage
            .search_functions("func", 10, None)
            .expect("поиск без фильтра");
        assert_eq!(all.len(), 2, "без фильтра должны найтись обе функции");

        // Только Python
        let py_only = storage
            .search_functions("func", 10, Some("python"))
            .expect("поиск python");
        assert_eq!(py_only.len(), 1, "с фильтром python — только одна функция");
        assert_eq!(py_only[0].name, "py_func");

        // Только Rust
        let rs_only = storage
            .search_functions("func", 10, Some("rust"))
            .expect("поиск rust");
        assert_eq!(rs_only.len(), 1, "с фильтром rust — только одна функция");
        assert_eq!(rs_only[0].name, "rs_func");
    }

    #[test]
    fn test_fts_with_dashes() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");

        let file_id = storage.upsert_file(&make_file("/src/deps.py")).unwrap();
        let func = FunctionRecord {
            id: None,
            file_id,
            name: "use_tree_sitter".to_string(),
            qualified_name: None,
            line_start: 1,
            line_end: 5,
            args: None,
            return_type: None,
            docstring: Some("Использует tree-sitter-python для разбора".to_string()),
            body: "def use_tree_sitter(): pass".to_string(),
            is_async: false,
            node_hash: "h_ts".to_string(),
            ..Default::default()
        };
        storage.insert_functions(&[func]).unwrap();

        // Поиск с дефисом не должен вернуть ошибку FTS5
        let results = storage
            .search_functions("tree-sitter-python", 10, None)
            .expect("поиск с дефисом не должен падать");
        assert_eq!(
            results.len(),
            1,
            "должна найтись функция с дефисом в docstring"
        );
    }

    #[test]
    fn test_build_fts_or_query() {
        // Один токен — префиксный терм.
        assert_eq!(build_fts_or_query("один"), "\"один\"*");
        // Многословный — OR между префиксными термами.
        assert_eq!(
            build_fts_or_query("цены продажи"),
            "\"цены\"* OR \"продажи\"*"
        );
        // Разделители (дефис, скобки) → отдельные токены, не ломают FTS.
        assert_eq!(build_fts_or_query("a-b c"), "\"a\"* OR \"b\"* OR \"c\"*");
        // Мусор без алфанумерики → откат на sanitize_fts_query (старое поведение).
        assert_eq!(build_fts_or_query("__"), sanitize_fts_query("__"));
        // Кавычка внутри фразы удваивается — иначе FTS5 отвечает
        // «unterminated string» вместо пустого результата.
        assert_eq!(sanitize_fts_query("\""), "\"\"\"\"");
        assert_eq!(sanitize_fts_query("a-\"b"), "\"a-\"\"b\"");
        assert_eq!(build_fts_or_query("\""), "\"\"\"\"");
    }

    #[test]
    fn test_fts_multiword_or() {
        let storage = Storage::open_in_memory().expect("Ошибка создания БД");
        let fid = storage.upsert_file(&make_file("/src/sales.bsl")).unwrap();
        let funcs = vec![
            FunctionRecord {
                id: None,
                file_id: fid,
                name: "РассчитатьЦенуПродажи".to_string(),
                qualified_name: None,
                line_start: 1,
                line_end: 3,
                args: None,
                return_type: None,
                docstring: Some("Расчёт цены продажи для реализации товаров".to_string()),
                body: "// цены продажи\nПроцедура РассчитатьЦенуПродажи() КонецПроцедуры"
                    .to_string(),
                is_async: false,
                node_hash: "mw1".to_string(),
                ..Default::default()
            },
            FunctionRecord {
                id: None,
                file_id: fid,
                name: "ОчиститьКэш".to_string(),
                qualified_name: None,
                line_start: 5,
                line_end: 6,
                args: None,
                return_type: None,
                docstring: Some("Очистка кэша".to_string()),
                body: "Процедура ОчиститьКэш() КонецПроцедуры".to_string(),
                is_async: false,
                node_hash: "mw2".to_string(),
                ..Default::default()
            },
        ];
        storage.insert_functions(&funcs).unwrap();

        // Многословный запрос-описание: раньше неявный AND давал пусто, теперь
        // OR по словам находит функцию по совпадению в имени/теле/docstring.
        let r = storage
            .search_functions("цены продажи реализация", 10, None)
            .expect("многословный поиск");
        assert!(
            r.iter().any(|f| f.name == "РассчитатьЦенуПродажи"),
            "многословный запрос должен найти РассчитатьЦенуПродажи, нашлось: {:?}",
            r.iter().map(|f| &f.name).collect::<Vec<_>>()
        );
        // Релевантная функция всплывает первой (bm25 + совпадения по словам).
        assert_eq!(r[0].name, "РассчитатьЦенуПродажи");
    }

    /// Схлопывание WAL без ожидания: чужое открытое чтение не должно стоить
    /// демону секунд простоя. Пока читатель держит снимок, перенос не
    /// завершается — метод обязан вернуться быстро и сказать об этом busy=1.
    #[test]
    fn checkpoint_truncate_nowait_не_ждёт_читателя() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");
        let storage = Storage::open_file(&db_path).unwrap();
        storage.upsert_file(&make_file("/one.py")).unwrap();

        // Второе соединение держит чтение до самого COMMIT.
        let reader = rusqlite::Connection::open(&db_path).unwrap();
        reader.execute_batch("BEGIN;").unwrap();
        let seen: i64 = reader
            .query_row("SELECT count(*) FROM files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(seen, 1);

        // Запись новее снимка читателя: в журнале гарантированно есть
        // страницы, которые перенести нельзя.
        storage.upsert_file(&make_file("/two.py")).unwrap();

        let before: i64 = storage
            .conn()
            .query_row("PRAGMA busy_timeout;", [], |row| row.get(0))
            .unwrap();

        let started = std::time::Instant::now();
        let (busy, _log, _done) = storage.checkpoint_truncate_nowait().unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "схлопывание ждало читателя {:?}",
            started.elapsed()
        );
        assert_eq!(busy, 1, "чужое чтение должно быть видно как busy=1");

        // Читатель отпустил базу — повтор проходит начисто.
        reader.execute_batch("COMMIT;").unwrap();
        let (busy2, _log2, _done2) = storage.checkpoint_truncate_nowait().unwrap();
        assert_eq!(busy2, 0, "без читателей журнал схлопывается целиком");

        // Прежнее ожидание занятой базы вернулось на место.
        let after: i64 = storage
            .conn()
            .query_row("PRAGMA busy_timeout;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn test_flush_to_disk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");

        // Создать in-memory БД и записать данные
        let storage = Storage::open_in_memory().unwrap();
        let rec = FileRecord {
            id: None,
            path: "test.py".to_string(),
            content_hash: "abc".to_string(),
            language: "python".to_string(),
            lines_total: 10,
            indexed_at: "2026-01-01".to_string(),
            mtime: None,
            file_size: None,
        };
        storage.upsert_file(&rec).unwrap();

        // Flush на диск
        storage.flush_to_disk(&db_path).unwrap();
        assert!(db_path.exists(), "файл БД должен появиться на диске");

        // Открыть с диска и проверить данные
        let storage2 = Storage::open_file(&db_path).unwrap();
        let file = storage2.get_file_by_path("test.py").unwrap();
        assert!(file.is_some(), "файл должен быть найден в дисковой копии");
        assert_eq!(file.unwrap().content_hash, "abc");
    }

    #[test]
    fn test_open_auto_in_memory_for_new_db() {
        // Новая БД (файл не существует) — должен выбрать in-memory
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");
        let config = memory::StorageConfig {
            mode: "auto".to_string(),
            memory_max_percent: 25,
            expected_bytes: 0,
        };

        let storage =
            Storage::open_auto(&db_path, &config).expect("open_auto должен работать для новой БД");

        // Проверяем что БД работает — вставляем файл
        storage.upsert_file(&make_file("/hello.py")).unwrap();
        let found = storage.get_file_by_path("/hello.py").unwrap();
        assert!(found.is_some());
    }

    #[test]
    fn test_open_auto_disk_mode() {
        // Явный режим disk — должен открыть файл
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");
        let config = memory::StorageConfig {
            mode: "disk".to_string(),
            memory_max_percent: 25,
            expected_bytes: 0,
        };

        let storage = Storage::open_auto(&db_path, &config).expect("open_auto disk режим");
        storage.upsert_file(&make_file("/hello.rs")).unwrap();
        assert!(
            db_path.exists(),
            "файл БД должен существовать в disk-режиме"
        );
    }

    #[test]
    fn test_open_auto_loads_existing_db() {
        // Сначала создаём файл БД, потом открываем через open_auto memory
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");

        // Создать файловую БД с данными
        {
            let s = Storage::open_file(&db_path).unwrap();
            s.upsert_file(&make_file("/existing.py")).unwrap();
        }

        // Открыть через open_auto в режиме memory — данные должны загрузиться
        let config = memory::StorageConfig {
            mode: "memory".to_string(),
            memory_max_percent: 25,
            expected_bytes: 0,
        };
        let storage = Storage::open_auto(&db_path, &config).unwrap();
        let found = storage.get_file_by_path("/existing.py").unwrap();
        assert!(
            found.is_some(),
            "данные из файла должны быть доступны в in-memory БД"
        );
    }

    /// H-1: база от старого бинарника (без таблиц содержимого) при открытии в
    /// память обязана получить ВСЮ цепочку миграций, а не только v2 и v3.
    /// Раньше v4/v5 пропускались, и первая же запись содержимого падала с
    /// «no such table: file_contents».
    #[test]
    fn test_open_auto_applies_all_migrations_to_existing_db() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");
        {
            let s = Storage::open_file(&db_path).unwrap();
            s.upsert_file(&make_file("/existing.py")).unwrap();
        }
        // Симулируем базу, созданную до появления таблиц содержимого.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "DROP TABLE IF EXISTS file_contents; DROP TABLE IF EXISTS text_contents;",
            )
            .unwrap();
            let left: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' \
                     AND name IN ('file_contents','text_contents')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(left, 0, "подготовка: таблиц содержимого быть не должно");
        }

        let config = memory::StorageConfig {
            mode: "memory".to_string(),
            memory_max_percent: 25,
            expected_bytes: 0,
        };
        let storage = Storage::open_auto(&db_path, &config).unwrap();

        let restored: i64 = storage
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' \
                 AND name IN ('file_contents','text_contents')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            restored, 2,
            "миграции v4 и v5 должны примениться при открытии в память"
        );

        // Настройки соединения на этом пути тоже выставляются (H-1).
        let fk: i64 = storage
            .conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            fk, 1,
            "внешние ключи включены явно, а не по умолчанию сборки"
        );
    }

    /// `serve` и демон открывают новую базу одновременно. Пока она не в WAL, чужая
    /// запись даёт «database is locked» сразу, и процесс завершался, не подождав.
    #[test]
    fn test_open_file_waits_for_writer_of_a_new_base() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");
        let writer = Connection::open(&db_path).unwrap();
        writer
            .execute_batch("CREATE TABLE t(x); BEGIN IMMEDIATE; INSERT INTO t VALUES (1);")
            .unwrap();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            writer.execute_batch("COMMIT;").unwrap();
        });

        let storage = Storage::open_file(&db_path).unwrap();
        writer.join().unwrap();
        let mode: String = storage
            .conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    /// `serve` создаёт недостающую базу, и демон может открыть её раньше, чем схема
    /// готова. На каком бы шаге создание ни застали, база в памяти должна получить
    /// всю схему, а поиск - находить записанное. Шаги берутся из самой схемы.
    #[test]
    fn test_open_auto_completes_schema_cut_at_any_step() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Служебные таблицы SQLite и FTS создаются сами, вместе с основными.
        let own = |name: &str, sql: &str| {
            name != "sqlite_sequence"
                && !(name.starts_with("fts_") && sql.starts_with("CREATE TABLE"))
        };
        let schema_of = |conn: &Connection| -> Vec<(String, String)> {
            let mut steps: Vec<(String, String)> = conn
                .prepare("SELECT name, sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY rowid")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            steps.retain(|(name, sql)| own(name, sql));
            steps
        };
        let names = |steps: &[(String, String)]| {
            let mut names: Vec<String> = steps.iter().map(|(name, _)| name.clone()).collect();
            names.sort();
            names
        };
        let steps = schema_of(&Storage::open_in_memory().unwrap().conn);
        assert!(steps.len() > 30, "шагов схемы: {}", steps.len());
        let config = memory::StorageConfig {
            mode: "memory".to_string(),
            memory_max_percent: 25,
            expected_bytes: 0,
        };

        for done in 0..=steps.len() {
            let db_path = tmp.path().join(format!("{done}.db"));
            {
                let conn = Connection::open(&db_path).unwrap();
                register_sql_functions(&conn).unwrap();
                for (_, sql) in &steps[..done] {
                    conn.execute_batch(sql).unwrap();
                }
            }

            let storage = Storage::open_auto(&db_path, &config)
                .unwrap_or_else(|e| panic!("создано шагов {done}: {e:#}"));
            assert_eq!(
                names(&schema_of(&storage.conn)),
                names(&steps),
                "создано шагов {done}"
            );

            let file_id = storage.upsert_file(&make_file("/new.py")).unwrap();
            storage
                .insert_functions(&[make_function(file_id, "needle")])
                .unwrap();
            let found = storage.search_functions("needle", 5, None).unwrap();
            assert_eq!(found.len(), 1, "создано шагов {done}: поиск");
        }
    }

    // ── Phase 1 (v0.7.0) тесты ─────────────────────────────────────────────

    /// Создать FileRecord с произвольным путём и языком (mtime/file_size заполнены).
    fn make_file_full(path: &str, language: &str, lines: usize) -> FileRecord {
        FileRecord {
            id: None,
            path: path.to_string(),
            content_hash: format!("hash_{}", path),
            language: language.to_string(),
            lines_total: lines,
            indexed_at: "2026-04-28T12:00:00".to_string(),
            mtime: Some(1714305600),
            file_size: Some((lines * 50) as i64),
        }
    }

    #[test]
    fn test_normalize_glob_replaces_double_star() {
        assert_eq!(normalize_glob("**/*.py"), "*/*.py");
        assert_eq!(normalize_glob("src/**/file.rs"), "src/*/file.rs");
        assert_eq!(normalize_glob("***/foo"), "*/foo");
        assert_eq!(normalize_glob("*.py"), "*.py");
    }

    #[test]
    fn test_expand_glob_braces() {
        // Одна группа.
        assert_eq!(
            expand_glob_braces("**/*.{bsl,xml}"),
            vec!["**/*.bsl", "**/*.xml"]
        );
        // Без braces — паттерн как есть.
        assert_eq!(expand_glob_braces("*.py"), vec!["*.py"]);
        // Две группы — декартово произведение.
        assert_eq!(
            expand_glob_braces("{src,tests}/*.{rs,toml}"),
            vec!["src/*.rs", "src/*.toml", "tests/*.rs", "tests/*.toml"]
        );
        // Одиночная альтернатива.
        assert_eq!(expand_glob_braces("a/{b}/c"), vec!["a/b/c"]);
        // Вложенность не поддерживается — литерально.
        assert_eq!(expand_glob_braces("{a,{b,c}}"), vec!["{a,{b,c}}"]);
        // Пустая группа — литерально.
        assert_eq!(expand_glob_braces("a{}b"), vec!["a{}b"]);
        // Незакрытая скобка — литерально.
        assert_eq!(expand_glob_braces("a{b,c"), vec!["a{b,c"]);
    }

    /// M-6: сегмент `**/` раскрывается в два варианта — «через каталоги» и
    /// «без них», иначе образец перестаёт совпадать с файлами в корне.
    #[test]
    fn doublestar_expands_to_with_and_without_segment() {
        assert_eq!(expand_doublestar("**/*.md"), vec!["*/*.md", "*.md"]);
        assert_eq!(
            expand_doublestar("src/**/mod.rs"),
            vec!["src/*/mod.rs", "src/mod.rs"]
        );
        // Без сегмента — образец как есть.
        assert_eq!(expand_doublestar("*.py"), vec!["*.py"]);
        // `**` без разделителя не трогаем — его схлопнёт normalize_glob.
        assert_eq!(expand_doublestar("src/**"), vec!["src/**"]);
        // Два сегмента — произведение вариантов. Порядок для OR-условий
        // безразличен, поэтому сравниваем как множество.
        let mut two = expand_doublestar("**/a/**/b.rs");
        two.sort();
        assert_eq!(two, vec!["*/a/*/b.rs", "*/a/b.rs", "a/*/b.rs", "a/b.rs"]);
    }

    /// M-6: полное раскрытие — сначала скобки, затем `**/`; файл в корне
    /// обязан попадать хотя бы в один вариант.
    #[test]
    fn glob_variants_cover_repository_root() {
        assert_eq!(expand_glob_variants("./src/*.py"), ["src/*.py"]);
        assert_eq!(strip_current_dir("././a.py"), "a.py");
        assert_eq!(strip_current_dir(".\\src\\a.py"), "src\\a.py");
        assert_eq!(strip_current_dir(".github/a.yml"), ".github/a.yml");
        let variants = expand_glob_variants("**/*.{md,toml}");
        assert!(
            variants.contains(&"*.md".to_string()),
            "корневой .md должен покрываться, получено: {variants:?}"
        );
        assert!(
            variants.contains(&"*.toml".to_string()),
            "корневой .toml должен покрываться, получено: {variants:?}"
        );
        // Вложенные пути не потеряны.
        assert!(variants.contains(&"*/*.md".to_string()));
        assert!(variants.contains(&"*/*.toml".to_string()));
    }

    #[test]
    fn test_slice_with_caps_full_file() {
        let content = "line1\nline2\nline3\nline4\nline5";
        let (body, n, truncated) = slice_with_caps(content, None, None, 100, 1000, 10_000).unwrap();
        assert_eq!(n, 5);
        assert!(!truncated);
        assert_eq!(body, "line1\nline2\nline3\nline4\nline5");
    }

    #[test]
    fn test_slice_with_caps_range() {
        let content = "a\nb\nc\nd\ne";
        let (body, n, truncated) =
            slice_with_caps(content, Some(2), Some(4), 100, 1000, 10_000).unwrap();
        assert_eq!(n, 3);
        assert!(!truncated);
        assert_eq!(body, "b\nc\nd");
    }

    #[test]
    fn test_slice_with_caps_soft_cap_lines() {
        let content = (1..=10)
            .map(|i| format!("line{}", i))
            .collect::<Vec<_>>()
            .join("\n");
        let (body, n, truncated) = slice_with_caps(&content, None, None, 3, 1000, 10_000).unwrap();
        assert_eq!(n, 3);
        assert!(truncated);
        assert_eq!(body, "line1\nline2\nline3");
    }

    #[test]
    fn test_slice_with_caps_hard_cap() {
        let content: String = "x".repeat(1000);
        let res = slice_with_caps(&content, None, None, 10_000, 100_000, 100);
        assert!(res.is_err(), "превышение hard-cap должно дать Err");
    }

    /// H-6: единственная строка длиннее мягкого лимита (минифицированный
    /// js/css/json). Раньше не влезала ни одна строка и наружу уходило пустое
    /// содержимое — файл был нечитаем ни целиком, ни диапазоном.
    #[test]
    fn test_slice_with_caps_single_line_longer_than_soft_cap() {
        let content: String = "z".repeat(3000);
        let (body, n, truncated) =
            slice_with_caps(&content, None, None, 10_000, 1000, 100_000).unwrap();
        assert_eq!(body.len(), 1000, "отдаётся начало строки по мягкому лимиту");
        assert_eq!(n, 1, "строка засчитана как возвращённая");
        assert!(truncated, "выдача неполна — признак обязателен");

        // Тот же файл диапазоном: раньше и это давало пустоту.
        let (body2, n2, truncated2) =
            slice_with_caps(&content, Some(1), Some(1), 10_000, 1000, 100_000).unwrap();
        assert_eq!(body2.len(), 1000);
        assert_eq!(n2, 1);
        assert!(truncated2);

        // Многобайтные символы: обрезка идёт по границе символа, не по байту.
        let wide: String = "я".repeat(2000);
        let (body3, _, _) = slice_with_caps(&wide, None, None, 10_000, 1001, 100_000).unwrap();
        assert!(
            body3.chars().all(|c| c == 'я'),
            "строка не разрезана посреди символа"
        );
        assert_eq!(
            body3.len(),
            1000,
            "1001 байт не делится на символы по 2 байта"
        );
    }

    #[test]
    fn test_stat_file_meta_existing_text() {
        let storage = Storage::open_in_memory().unwrap();
        let id = storage
            .upsert_file(&make_file_full("/cfg.yaml", "yaml", 50))
            .unwrap();
        // upsert_file пишет mtime/file_size из FileRecord; здесь дополнительно
        // фиксируем точные значения через update_file_metadata (те же).
        storage
            .update_file_metadata("/cfg.yaml", 1714305600, 2500)
            .unwrap();
        // Помечаем как text-файл (есть запись в text_files).
        storage
            .insert_text_file(&TextFileRecord {
                id: None,
                file_id: id,
                content: "key: value\n".repeat(50),
            })
            .unwrap();

        let r = storage.stat_file_meta("/cfg.yaml").unwrap();
        assert!(r.exists);
        assert_eq!(r.path, "/cfg.yaml");
        assert_eq!(r.language.as_deref(), Some("yaml"));
        assert_eq!(r.lines_total, Some(50));
        assert_eq!(r.mtime, Some(1714305600));
        assert_eq!(r.size, Some(2500));
        assert_eq!(r.category.as_deref(), Some("text"));
    }

    /// Регрессия: upsert_file сам пишет mtime/file_size из FileRecord
    /// (без отдельного update_file_metadata). Защищает инкрементальный путь
    /// watcher'а от записи строки с mtime=NULL/file_size=NULL.
    #[test]
    fn test_upsert_file_persists_mtime_and_size() {
        let storage = Storage::open_in_memory().unwrap();
        // make_file_full: mtime=Some(1714305600), file_size=Some(50*50)
        storage
            .upsert_file(&make_file_full("/new.bsl", "bsl", 50))
            .unwrap();

        let rec = storage
            .get_file_by_path("/new.bsl")
            .unwrap()
            .expect("файл должен быть в индексе");
        assert_eq!(
            rec.mtime,
            Some(1714305600),
            "mtime должен записаться через upsert_file"
        );
        assert_eq!(
            rec.file_size,
            Some(2500),
            "file_size должен записаться через upsert_file"
        );

        // Повторный upsert с None в mtime/file_size не должен затирать уже записанные
        // значения (COALESCE на пути ON CONFLICT DO UPDATE).
        let mut updated = make_file_full("/new.bsl", "bsl", 60);
        updated.mtime = None;
        updated.file_size = None;
        storage.upsert_file(&updated).unwrap();

        let rec2 = storage.get_file_by_path("/new.bsl").unwrap().unwrap();
        assert_eq!(
            rec2.mtime,
            Some(1714305600),
            "None не должен затирать существующий mtime"
        );
        assert_eq!(
            rec2.file_size,
            Some(2500),
            "None не должен затирать существующий file_size"
        );
        assert_eq!(rec2.lines_total, 60, "прочие поля при этом обновляются");
    }

    #[test]
    fn test_stat_file_meta_existing_code() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_file(&make_file_full("/lib.py", "python", 30))
            .unwrap();
        // Без insert_text_file — это code-файл
        let r = storage.stat_file_meta("/lib.py").unwrap();
        assert!(r.exists);
        assert_eq!(r.category.as_deref(), Some("code"));
    }

    #[test]
    fn test_stat_file_meta_missing() {
        let storage = Storage::open_in_memory().unwrap();
        let r = storage.stat_file_meta("/nonexistent").unwrap();
        assert!(!r.exists);
        assert!(r.language.is_none());
    }

    fn counted_file_storage(
        expire: bool,
    ) -> (Storage, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let storage = Storage::open_in_memory().unwrap();
        for i in 0..4100 {
            storage
                .upsert_file(&make_file_full(&format!("/src/{i:05}.rs"), "rust", 1))
                .unwrap();
        }
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        storage
            .conn
            .create_scalar_function(
                "unicode_nfc",
                1,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                move |ctx| {
                    let previous = counter.fetch_add(1, Ordering::SeqCst);
                    if expire && previous == 0 {
                        search_support::expire_search_deadline_for_test();
                    }
                    let path: String = ctx.get(0)?;
                    Ok(path.nfc().collect::<String>())
                },
            )
            .unwrap();
        (storage, count)
    }

    #[test]
    fn bounded_file_list_counts_candidates_and_stops_at_limit() {
        use search_support::{SearchBudget, SearchStop};
        use std::sync::atomic::Ordering;
        let (storage, count) = counted_file_storage(false);
        let result = storage
            .list_files_filtered_budgeted(Some("*.rs"), None, None, 1, SearchBudget::multi_repo())
            .unwrap();
        assert_eq!(result.files.len(), 1);
        assert_eq!(result.usage.files, 1);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(result.usage.stopped, Some(SearchStop::Matches));
        assert!(!result.complete);
        for pattern in ["*.missing", "*04099.rs"] {
            count.store(0, Ordering::SeqCst);
            let budget = SearchBudget::new(7, usize::MAX, usize::MAX, usize::MAX);
            let result = storage
                .list_files_filtered_budgeted(Some(pattern), None, None, 1, budget)
                .unwrap();
            assert!(result.files.is_empty());
            assert_eq!(result.usage.files, 7);
            assert_eq!(count.load(Ordering::SeqCst), 7);
            assert_eq!(result.usage.stopped, Some(SearchStop::Files));
            assert!(!result.complete);
        }
    }

    #[tokio::test]
    async fn bounded_file_list_deadline_limits_sqlite_steps() {
        use search_support::{search_scope, SearchBudget, SearchStop};
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let (storage, count) = counted_file_storage(true);
        let (expired, _) = search_scope(SearchBudget::multi_repo(), Duration::ZERO, 10, async {
            storage
                .list_files_filtered_budgeted(
                    Some("*.rs"),
                    None,
                    None,
                    10,
                    SearchBudget::multi_repo(),
                )
                .unwrap()
        })
        .await;
        assert_eq!(expired.usage.files, 0);
        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert_eq!(expired.usage.stopped, Some(SearchStop::Cancelled));
        let (during, _) = search_scope(
            SearchBudget::multi_repo(),
            Duration::from_secs(30),
            10,
            async {
                storage
                    .list_files_filtered_budgeted(
                        Some("*.rs"),
                        None,
                        None,
                        10,
                        SearchBudget::multi_repo(),
                    )
                    .unwrap()
            },
        )
        .await;
        assert_eq!(during.usage.files, 1);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(during.usage.stopped, Some(SearchStop::Cancelled));
        assert!(!during.complete);
    }

    #[test]
    fn bounded_file_list_uses_path_index_without_sorting() {
        let storage = Storage::open_in_memory().unwrap();
        let (sql, params) =
            Storage::bounded_files_query(Some("*.rs"), Some("/src_"), Some("rust"), 7);
        let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| &**p).collect();
        let mut stmt = storage
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let plan = stmt
            .query_map(refs.as_slice(), |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n");
        assert!(plan.contains("idx_files_path"), "{plan}");
        assert!(!plan.contains("TEMP B-TREE"), "{plan}");
    }

    #[test]
    fn bounded_file_list_preserves_single_filter_semantics() {
        use search_support::SearchBudget;
        let storage = Storage::open_in_memory().unwrap();
        for (path, lang) in [
            ("/src_100%/cafe\u{301}.rs", "rust"),
            ("/src_100%/other.toml", "text"),
            ("/srcX100z/other.rs", "rust"),
            ("/src_100%/other.py", "python"),
        ] {
            storage.upsert_file(&make_file_full(path, lang, 1)).unwrap();
        }
        for (pattern, prefix, language) in [
            (Some("*.{rs,toml}"), Some("/src_100%/"), None),
            (Some("*café.rs"), None, Some("rust")),
            (None, Some("/src_100%/café"), Some("rust")),
            (Some("*.missing"), None, None),
            (None, None, None),
        ] {
            let single = storage
                .list_files_filtered(pattern, prefix, language, 20, 0)
                .unwrap();
            let bounded = storage
                .list_files_filtered_budgeted(
                    pattern,
                    prefix,
                    language,
                    20,
                    SearchBudget::multi_repo(),
                )
                .unwrap();
            assert!(bounded.complete);
            assert_eq!(bounded.usage.files, 4);
            assert_eq!(
                bounded.files.iter().map(|f| &f.path).collect::<Vec<_>>(),
                single.iter().map(|f| &f.path).collect::<Vec<_>>(),
            );
        }
    }

    #[test]
    fn test_list_files_pattern_glob() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_file(&make_file_full("/src/auth/login.py", "python", 10))
            .unwrap();
        storage
            .upsert_file(&make_file_full("/src/utils/helpers.py", "python", 20))
            .unwrap();
        storage
            .upsert_file(&make_file_full("/docs/readme.md", "markdown", 30))
            .unwrap();

        let py = storage
            .list_files_filtered(Some("**/*.py"), None, None, 100, 0)
            .unwrap();
        assert_eq!(py.len(), 2);
        for f in &py {
            assert!(f.path.ends_with(".py"));
        }

        let auth = storage
            .list_files_filtered(Some("/src/auth/*"), None, None, 100, 0)
            .unwrap();
        assert_eq!(auth.len(), 1);
        assert_eq!(auth[0].path, "/src/auth/login.py");
    }

    /// M-12: подсчёт под теми же фильтрами, что и выборка. Нужен, чтобы выдача
    /// могла сказать «показано N из M», а не выглядеть полным перечнем.
    #[test]
    fn test_count_files_matches_list_filters() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_file(&make_file_full("/src/auth/login.py", "python", 10))
            .unwrap();
        storage
            .upsert_file(&make_file_full("/src/utils/helpers.py", "python", 20))
            .unwrap();
        storage
            .upsert_file(&make_file_full("/src/utils/extra.py", "python", 20))
            .unwrap();
        storage
            .upsert_file(&make_file_full("/docs/readme.md", "markdown", 30))
            .unwrap();

        // Потолок выборки урезает список, счётчик — нет.
        let shown = storage
            .list_files_filtered(Some("**/*.py"), None, None, 2, 0)
            .unwrap();
        assert_eq!(shown.len(), 2, "выборка упёрлась в потолок");
        assert_eq!(
            storage
                .count_files_filtered(Some("**/*.py"), None, None)
                .unwrap(),
            3
        );

        // Те же фильтры, что у выборки: префикс пути и язык.
        assert_eq!(
            storage
                .count_files_filtered(None, Some("/src/"), None)
                .unwrap(),
            3
        );
        assert_eq!(
            storage
                .count_files_filtered(None, None, Some("markdown"))
                .unwrap(),
            1
        );

        // Без фильтров — все файлы; ничего не подошло — ноль.
        assert_eq!(storage.count_files_filtered(None, None, None).unwrap(), 4);
        assert_eq!(
            storage
                .count_files_filtered(Some("**/*.rs"), None, None)
                .unwrap(),
            0
        );
    }

    #[test]
    fn test_list_files_path_prefix() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_file(&make_file_full("/src/a.py", "python", 1))
            .unwrap();
        storage
            .upsert_file(&make_file_full("/src/b.py", "python", 1))
            .unwrap();
        storage
            .upsert_file(&make_file_full("/test/c.py", "python", 1))
            .unwrap();

        let r = storage
            .list_files_filtered(None, Some("/src/"), None, 100, 0)
            .unwrap();
        assert_eq!(r.len(), 2);
        for f in &r {
            assert!(f.path.starts_with("/src/"));
        }
    }

    /// H-5: префикс с подчёркиванием. Спецсимволы LIKE экранируются обратным
    /// слэшем, но без оговорки ESCAPE SQLite считает его обычным символом и
    /// ищет путь, где слэш стоит буквально, — совпадений не бывает никогда.
    #[test]
    fn test_list_files_path_prefix_with_underscore() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_file(&make_file_full("/src/daemon_core/worker.rs", "rust", 1))
            .unwrap();
        storage
            .upsert_file(&make_file_full("/src/daemon_core/runner.rs", "rust", 1))
            .unwrap();
        storage
            .upsert_file(&make_file_full("/src/storage/mod.rs", "rust", 1))
            .unwrap();

        let r = storage
            .list_files_filtered(None, Some("/src/daemon_core/"), None, 100, 0)
            .unwrap();
        assert_eq!(r.len(), 2, "путь с подчёркиванием обязан находиться");

        // Подчёркивание — не «любой символ»: соседний каталог не подхватывается.
        storage
            .upsert_file(&make_file_full("/src/daemonXcore/other.rs", "rust", 1))
            .unwrap();
        let r2 = storage
            .list_files_filtered(None, Some("/src/daemon_core/"), None, 100, 0)
            .unwrap();
        assert_eq!(r2.len(), 2, "подчёркивание не должно работать как шаблон");

        // Процент в имени каталога — тот же класс.
        storage
            .upsert_file(&make_file_full("/src/100%done/x.rs", "rust", 1))
            .unwrap();
        let r3 = storage
            .list_files_filtered(None, Some("/src/100%done/"), None, 100, 0)
            .unwrap();
        assert_eq!(r3.len(), 1, "путь с процентом обязан находиться");
    }

    #[test]
    fn test_list_files_language_filter() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_file(&make_file_full("/a.py", "python", 1))
            .unwrap();
        storage
            .upsert_file(&make_file_full("/b.rs", "rust", 1))
            .unwrap();
        storage
            .upsert_file(&make_file_full("/c.py", "python", 1))
            .unwrap();

        let r = storage
            .list_files_filtered(None, None, Some("rust"), 100, 0)
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].language, "rust");
    }

    #[test]
    fn test_read_file_text_full() {
        let storage = Storage::open_in_memory().unwrap();
        let id = storage
            .upsert_file(&make_file_full("/r.txt", "text", 3))
            .unwrap();
        storage
            .insert_text_file(&TextFileRecord {
                id: None,
                file_id: id,
                content: "alpha\nbeta\ngamma".to_string(),
            })
            .unwrap();
        let r = storage
            .read_file_text(
                "/r.txt",
                ReadFileOptions::new(None, None, 100, 10_000, 100_000, None),
            )
            .unwrap()
            .unwrap();
        assert_eq!(r.category, "text");
        assert_eq!(r.lines_returned, 3);
        assert_eq!(r.lines_total, 3);
        assert!(!r.truncated);
        assert_eq!(r.content, "alpha\nbeta\ngamma");
    }

    #[test]
    fn test_read_file_text_range() {
        let storage = Storage::open_in_memory().unwrap();
        let id = storage
            .upsert_file(&make_file_full("/r.txt", "text", 5))
            .unwrap();
        storage
            .insert_text_file(&TextFileRecord {
                id: None,
                file_id: id,
                content: "1\n2\n3\n4\n5".to_string(),
            })
            .unwrap();
        let r = storage
            .read_file_text(
                "/r.txt",
                ReadFileOptions::new(Some(2), Some(4), 100, 10_000, 100_000, None),
            )
            .unwrap()
            .unwrap();
        assert_eq!(r.lines_returned, 3);
        assert_eq!(r.content, "2\n3\n4");
    }

    #[test]
    fn test_read_file_text_code_returns_empty_category_code() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .upsert_file(&make_file_full("/lib.py", "python", 10))
            .unwrap();
        // text_files не заполнен — это code-файл
        let r = storage
            .read_file_text(
                "/lib.py",
                ReadFileOptions::new(None, None, 100, 10_000, 100_000, None),
            )
            .unwrap()
            .unwrap();
        assert_eq!(r.category, "code");
        assert!(r.content.is_empty());
    }

    #[test]
    fn test_read_file_text_missing() {
        let storage = Storage::open_in_memory().unwrap();
        let r = storage
            .read_file_text(
                "/nope",
                ReadFileOptions::new(None, None, 100, 10_000, 100_000, None),
            )
            .unwrap();
        assert!(r.is_none());
    }

    #[test]
    fn test_grep_text_basic_match() {
        let storage = Storage::open_in_memory().unwrap();
        let id = storage
            .upsert_file(&make_file_full("/cfg.yaml", "yaml", 5))
            .unwrap();
        storage
            .insert_text_file(&TextFileRecord {
                id: None,
                file_id: id,
                content: "host: 10.0.0.1\nport: 8080\nname: example\n".to_string(),
            })
            .unwrap();
        let (m, truncated, _) = storage
            .grep_text_filtered(r"port:\s*\d+", None, None, 100, 0, 1_000_000)
            .unwrap();
        assert!(!truncated);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].path, "/cfg.yaml");
        assert_eq!(m[0].line, 2);
        assert!(m[0].content.contains("port: 8080"));
        assert!(m[0].context.is_empty());
    }

    /// M-10: якорь `^` обязан означать начало СТРОКИ, а не начало файла.
    /// Раньше быстрый отказ в `grep_zstd_stream` применял выражение к тексту
    /// целиком и выбрасывал файл до построчного обхода.
    #[test]
    fn test_grep_text_line_anchor_matches_inner_line() {
        let storage = Storage::open_in_memory().unwrap();
        let id = storage
            .upsert_file(&make_file_full("/cfg.yaml", "yaml", 3))
            .unwrap();
        storage
            .insert_text_file(&TextFileRecord {
                id: None,
                file_id: id,
                content: "host: 10.0.0.1\nport: 8080\nname: example\n".to_string(),
            })
            .unwrap();

        let (m, _, _) = storage
            .grep_text_filtered(r"^port:", None, None, 100, 0, 1_000_000)
            .unwrap();
        assert_eq!(
            m.len(),
            1,
            "^ должен совпадать с началом строки, а не файла"
        );
        assert_eq!(m[0].line, 2);

        let (m_end, _, _) = storage
            .grep_text_filtered(r"8080$", None, None, 100, 0, 1_000_000)
            .unwrap();
        assert_eq!(
            m_end.len(),
            1,
            "$ должен совпадать с концом строки, а не файла"
        );
        assert_eq!(m_end[0].line, 2);
    }

    /// H-3: файл с нечитаемым содержимым (битый blob) пропускался молча, и
    /// неполная выдача была неотличима от честного «ничего не найдено».
    /// Теперь такие файлы считаются, а слой выдачи может предупредить.
    #[test]
    fn test_grep_code_counts_unreadable_files() {
        let storage = Storage::open_in_memory().unwrap();
        let good = storage
            .upsert_file(&make_file_full("/good.py", "python", 2))
            .unwrap();
        storage
            .upsert_file_content(good, "def bar():\n    return 1\n", 4096)
            .unwrap();
        let bad = storage
            .upsert_file(&make_file_full("/bad.py", "python", 2))
            .unwrap();
        storage
            .upsert_file_content(bad, "def bar():\n    return 2\n", 4096)
            .unwrap();
        // Портим содержимое второго файла: распаковка на нём не пройдёт.
        storage
            .conn()
            .execute(
                "UPDATE file_contents SET content_blob = X'00010203' WHERE file_id = ?1",
                params![bad],
            )
            .unwrap();

        let (m, truncated, unreadable) = storage
            .grep_code_filtered(r"def bar", None, None, 100, 0, 1_000_000)
            .unwrap();
        assert_eq!(m.len(), 1, "читаемый файл найден");
        assert!(!truncated);
        assert_eq!(unreadable, 1, "нечитаемый файл обязан быть посчитан");

        // На здоровой базе счётчик остаётся нулевым — поле в ответе не появится.
        let (_, _, none_bad) = storage
            .grep_code_filtered(r"return 1", Some("/good.py"), None, 100, 0, 1_000_000)
            .unwrap();
        assert_eq!(none_bad, 0);
    }

    #[test]
    fn grep_code_trigrams_keep_unicode_order_and_unsearchable_files() {
        use search_support::SearchBudget;
        use std::sync::atomic::AtomicBool;

        let mut storage = Storage::open_in_memory().unwrap();
        let files = [
            ("/c.py", "ненужный файл", 4096),
            ("/b.py", "\u{1c80}ызов\r\nВЫЗОВ", 4096),
            ("/a.py", "\u{feff}вызов", 4096),
            ("/d.py", "вызов\0", 4096),
            ("/e.py", "oversize", 0),
        ];
        for (path, text, limit) in files {
            let id = storage
                .upsert_file(&make_file_full(path, "python", 2))
                .unwrap();
            storage.upsert_file_content(id, text, limit).unwrap();
        }
        let bad = storage
            .upsert_file(&make_file_full("/broken.py", "python", 1))
            .unwrap();
        storage
            .upsert_file_content_blob(bad, Some(&[1, 2, 3]))
            .unwrap();
        let grep = |storage: &Storage, pattern, budget| {
            storage
                .grep_code_filtered_budgeted(pattern, None, None, 50, 1, 1 << 20, budget, 0)
                .unwrap()
        };
        let hits = |matches: &[GrepTextMatch]| {
            matches
                .iter()
                .map(|m| (m.path.clone(), m.line, m.content.clone()))
                .collect::<Vec<_>>()
        };
        let baseline = grep(&storage, "(?i)вызов", SearchBudget::UNLIMITED);
        assert_eq!(hits(&baseline.0).len(), 4);
        assert_eq!(
            storage
                .configure_code_trigrams(true, &AtomicBool::new(true))
                .unwrap(),
            None
        );
        assert!(
            !grep(&storage, "(?i)вызов", SearchBudget::UNLIMITED)
                .3
                .trigram_prefilter
        );
        assert_eq!(
            storage
                .configure_code_trigrams(true, &AtomicBool::new(false))
                .unwrap(),
            Some(6)
        );
        let optimized = grep(&storage, "(?i)вызов", SearchBudget::UNLIMITED);
        assert!(optimized.3.trigram_prefilter);
        assert!(optimized.3.dependent_files.is_empty());
        assert_eq!(hits(&optimized.0), hits(&baseline.0));
        assert_eq!((optimized.3.oversize, optimized.3.unreadable), (1, 1));
        assert_eq!(optimized.3.files, 5);
        assert!(
            !grep(&storage, "(?i)вызов|x", SearchBudget::UNLIMITED)
                .3
                .trigram_prefilter
        );
        assert!(
            !grep(&storage, "(?i)вызов", SearchBudget::other_category())
                .3
                .trigram_prefilter
        );
        storage
            .configure_code_trigrams(false, &AtomicBool::new(false))
            .unwrap();
        assert!(
            !grep(&storage, "(?i)вызов", SearchBudget::UNLIMITED)
                .3
                .trigram_prefilter
        );
    }

    #[test]
    fn grep_code_trigrams_track_writes_and_fall_back_for_common_queries() {
        use search_support::SearchBudget;
        use std::sync::atomic::AtomicBool;

        let mut storage = Storage::open_in_memory().unwrap();
        let id = storage
            .upsert_file(&make_file_full("/a.py", "python", 1))
            .unwrap();
        storage.upsert_file_content(id, "old_text", 4096).unwrap();
        storage
            .configure_code_trigrams(true, &AtomicBool::new(false))
            .unwrap();
        let grep = |storage: &Storage, pattern| {
            storage
                .grep_code_filtered_budgeted(
                    pattern,
                    None,
                    None,
                    5,
                    0,
                    1 << 20,
                    SearchBudget::UNLIMITED,
                    0,
                )
                .unwrap()
        };
        assert!(grep(&storage, "new_text").0.is_empty());
        storage.upsert_file_content(id, "new_text", 4096).unwrap();
        assert!(grep(&storage, "old_text").0.is_empty());
        let matched = grep(&storage, "old_text|new_text");
        assert!(matched.3.trigram_prefilter);
        assert_eq!(matched.0[0].content, "new_text");
        // A writer that knows only about file_contents still leaves the file
        // visible to grep; the triggers move it to the ordinary scan.
        storage
            .conn()
            .execute(
                "UPDATE file_contents SET content_blob = ?1 WHERE file_id = ?2",
                params![Storage::compress_content("external_update").unwrap(), id],
            )
            .unwrap();
        assert!(grep(&storage, "new_text").0.is_empty());
        let raw_update = grep(&storage, "external_update");
        assert!(raw_update.3.trigram_prefilter);
        assert_eq!(raw_update.0[0].path, "/a.py");
        assert_eq!(
            storage
                .configure_code_trigrams(true, &AtomicBool::new(false))
                .unwrap(),
            Some(1)
        );
        storage
            .conn()
            .execute("DELETE FROM files WHERE id = ?1", [id])
            .unwrap();
        let deleted = grep(&storage, "external_update");
        assert!(deleted.0.is_empty());
        assert_eq!(deleted.3.files, 0);

        storage.begin_batch().unwrap();
        for i in 0..300 {
            let id = storage
                .upsert_file(&make_file_full(&format!("/common_{i:03}.py"), "python", 1))
                .unwrap();
            storage
                .upsert_file_content(id, "common_text", 4096)
                .unwrap();
        }
        storage.commit_batch().unwrap();
        let common = grep(&storage, "common_text");
        assert!(!common.3.trigram_prefilter);
        assert_eq!(common.0.len(), 5);
    }

    #[test]
    fn grep_code_trigrams_narrow_long_literals_with_common_fragments() {
        use std::sync::atomic::AtomicBool;

        let mut storage = Storage::open_in_memory().unwrap();
        let literal = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
        let chars: Vec<char> = literal.chars().collect();
        let coarse_windows = chars.windows(3);
        let coarse_step = coarse_windows.len().div_ceil(8);
        let distraction = coarse_windows
            .step_by(coarse_step)
            .map(|gram| gram.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join(" ");
        storage.begin_batch().unwrap();
        let matched = storage
            .upsert_file(&make_file_full("/matched.py", "python", 1))
            .unwrap();
        storage.upsert_file_content(matched, literal, 4096).unwrap();
        for i in 0..300 {
            let id = storage
                .upsert_file(&make_file_full(&format!("/partial_{i:03}.py"), "python", 1))
                .unwrap();
            storage.upsert_file_content(id, &distraction, 4096).unwrap();
        }
        storage.commit_batch().unwrap();
        storage
            .configure_code_trigrams(true, &AtomicBool::new(false))
            .unwrap();
        let (matches, _, _, usage) = storage
            .grep_code_filtered_budgeted(
                &format!("(?i){literal}"),
                None,
                None,
                30,
                0,
                1 << 20,
                search_support::SearchBudget::UNLIMITED,
                0,
            )
            .unwrap();
        assert!(usage.trigram_prefilter);
        assert_eq!(usage.files, 1);
        assert_eq!(matches[0].path, "/matched.py");
    }

    /// Бюджет grep считается по файлам в порядке пути, как при чтении по одному,
    /// и на наборе больше одной порции распаковки: остановка по числу файлов,
    /// по распакованным байтам внутри файла и по числу совпадений; файлы
    /// сверх лимита размера, с испорченным содержимым, с BOM и `\r\n`.
    #[test]
    fn test_grep_code_budget_stops_match_sequential_scan() {
        use search_support::{SearchBudget, SearchStop};
        let storage = Storage::open_in_memory().unwrap();
        let mut sizes = Vec::new();
        for i in 0..600usize {
            let mut text = String::new();
            if i % 7 == 0 {
                text.push('\u{feff}');
            }
            let eol = if i % 3 == 0 { "\r\n" } else { "\n" };
            for line in 0..4 {
                text.push_str(&format!("value_{i}_{line} = {line}{eol}"));
            }
            if i % 50 == 0 {
                text.push_str(&format!("needle = {i}{eol}"));
            }
            let id = storage
                .upsert_file(&make_file_full(&format!("/f{i:04}.py"), "python", 5))
                .unwrap();
            let max_size = if i == 101 || i == 501 { 8 } else { 1 << 20 };
            storage.upsert_file_content(id, &text, max_size).unwrap();
            if max_size == 8 {
                sizes.push(0);
            } else if i == 290 || i == 410 {
                storage
                    .conn()
                    .execute(
                        "UPDATE file_contents SET content_blob = X'00010203' WHERE file_id = ?1",
                        params![id],
                    )
                    .unwrap();
                sizes.push(0);
            } else {
                sizes.push(text.len());
            }
        }
        let grep = |limit: usize, budget: SearchBudget| {
            storage
                .grep_code_filtered_budgeted("needle", None, None, limit, 0, 1 << 20, budget, 0)
                .unwrap()
        };
        let lines = |found: &[GrepTextMatch]| -> Vec<String> {
            found.iter().map(|m| m.content.clone()).collect()
        };
        let needles = |upto: usize| -> Vec<String> {
            (0..upto)
                .step_by(50)
                .map(|i| format!("needle = {i}"))
                .collect()
        };

        let (found, _, unreadable, usage) = grep(100, SearchBudget::UNLIMITED);
        assert_eq!(lines(&found), needles(600));
        assert_eq!((unreadable, usage.oversize), (2, 2));
        assert_eq!((usage.files, usage.stopped), (600, None));
        assert_eq!(usage.uncompressed_bytes, sizes.iter().sum::<usize>());

        let (found, _, _, _) = storage
            .grep_code_filtered_budgeted(
                r"^value_\d+_0 = 0$",
                None,
                None,
                1000,
                0,
                1 << 20,
                SearchBudget::UNLIMITED,
                0,
            )
            .unwrap();
        assert_eq!(
            found.len(),
            596,
            "BOM снят и переводы строк заменены во всех читаемых файлах"
        );

        let (found, _, unreadable, usage) = grep(
            100,
            SearchBudget::new(300, usize::MAX, usize::MAX, usize::MAX),
        );
        assert_eq!(lines(&found), needles(300));
        assert_eq!((unreadable, usage.oversize, usage.files), (1, 1, 300));
        assert_eq!(usage.dependent_files.len(), 300);
        assert_eq!(usage.stopped, Some(SearchStop::Files));

        let cap = sizes[..400].iter().sum::<usize>() + 10;
        let (found, _, unreadable, usage) = grep(
            100,
            SearchBudget::new(usize::MAX, usize::MAX, cap, usize::MAX),
        );
        assert_eq!(lines(&found), needles(400));
        assert_eq!((unreadable, usage.oversize, usage.files), (1, 1, 401));
        assert_eq!(usage.uncompressed_bytes, cap);
        assert_eq!(usage.stopped, Some(SearchStop::UncompressedBytes));

        let (found, _, _, usage) = grep(5, SearchBudget::UNLIMITED);
        assert_eq!(lines(&found), needles(250));
        assert_eq!(usage.stopped, Some(SearchStop::Matches));
    }

    /// Потолок порции по распакованным байтам берёт размер из шапки кадра,
    /// который пишет `compress_content`, и не превышает предела.
    #[test]
    fn test_frame_decoded_len_reads_content_size() {
        let text = "Процедура Тест()\n".repeat(4096);
        let blob = Storage::compress_content(&text).unwrap();
        assert!(blob.len() * 10 < text.len());
        assert_eq!(frame_decoded_len(&blob, usize::MAX), text.len());
        assert_eq!(frame_decoded_len(&blob, 1000), 1000);
        assert_eq!(frame_decoded_len(b"not a zstd frame", 77), 77);
    }

    /// Повреждённый кадр zstd отдаёт до ошибки разное число байт в зависимости
    /// от предела чтения: расход считается с пределом по остатку бюджета.
    #[test]
    fn test_grep_code_byte_budget_inside_corrupted_blob() {
        use search_support::{SearchBudget, SearchStop};
        let storage = Storage::open_in_memory().unwrap();
        let mut blob = Storage::compress_content("needle = 1\n").unwrap();
        blob[6] = 0x10;
        let a = storage
            .upsert_file(&make_file_full("/a.py", "python", 1))
            .unwrap();
        storage.upsert_file_content_blob(a, Some(&blob)).unwrap();
        let b = storage
            .upsert_file(&make_file_full("/b.py", "python", 1))
            .unwrap();
        storage
            .upsert_file_content(b, "needle = 2\n", 4096)
            .unwrap();
        let (found, _, unreadable, usage) = storage
            .grep_code_filtered_budgeted(
                "needle",
                None,
                None,
                10,
                0,
                1 << 20,
                SearchBudget::new(usize::MAX, usize::MAX, 1, usize::MAX),
                0,
            )
            .unwrap();
        assert!(found.is_empty());
        assert_eq!(
            (unreadable, usage.files, usage.uncompressed_bytes),
            (0, 1, 1)
        );
        assert_eq!(usage.dependent_files, vec!["/a.py".to_string()]);
        assert_eq!(usage.stopped, Some(SearchStop::UncompressedBytes));
    }

    /// Строка, поле которой не читается, даёт ошибку, только если учёт до неё
    /// доходит: после точки остановки её как будто нет, как при чтении по одному.
    #[test]
    fn test_grep_code_unreadable_row_after_budget_stop() {
        use search_support::{SearchBudget, SearchStop};
        let storage = Storage::open_in_memory().unwrap();
        for path in ["/a.py", "/b.py"] {
            let id = storage
                .upsert_file(&make_file_full(path, "python", 1))
                .unwrap();
            storage
                .upsert_file_content(id, "needle = 1\n", 4096)
                .unwrap();
        }
        let grep = |budget: SearchBudget| {
            storage.grep_code_filtered_budgeted("needle", None, None, 10, 0, 1 << 20, budget, 0)
        };
        let files = |n: usize| SearchBudget::new(n, usize::MAX, usize::MAX, usize::MAX);
        let a_compressed = grep(files(1)).unwrap().3.compressed_bytes;
        let corrupt = |sql: &str| {
            storage
                .conn()
                .execute(
                    &format!(
                        "UPDATE file_contents SET {sql} WHERE file_id = \
                         (SELECT id FROM files WHERE path = '/b.py')"
                    ),
                    [],
                )
                .unwrap();
        };

        // Последний допустимый файл и конец выборки: проход завершён, не остановлен.
        let (found, _, _, usage) = grep(files(2)).unwrap();
        assert_eq!((found.len(), usage.files, usage.stopped), (2, 2, None));

        corrupt("content_blob = 'not a blob'");
        let (found, _, _, usage) = grep(files(1)).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, "/a.py");
        assert_eq!((usage.files, usage.stopped), (1, Some(SearchStop::Files)));
        assert_eq!(usage.dependent_files, vec!["/a.py".to_string()]);
        let err = grep(files(2)).unwrap_err().to_string();
        assert!(
            err.contains("Invalid type"),
            "до строки дошли - ошибка: {err}"
        );

        // Признак oversize читается после проверки сжатых байт.
        corrupt("content_blob = X'00010203', oversize = 'x'");
        let (_, _, _, usage) = grep(SearchBudget::new(
            usize::MAX,
            a_compressed + 3,
            usize::MAX,
            usize::MAX,
        ))
        .unwrap();
        assert_eq!(usage.stopped, Some(SearchStop::CompressedBytes));
        assert!(grep(SearchBudget::UNLIMITED).is_err());
        // ...и после проверки остатка распакованных байт.
        let (_, _, _, usage) =
            grep(SearchBudget::new(usize::MAX, usize::MAX, 0, usize::MAX)).unwrap();
        assert_eq!(usage.stopped, Some(SearchStop::UncompressedBytes));
    }

    /// При ошибке чтения содержимого путь строки уже в `dependent_files`, при
    /// ошибке чтения пути - ещё нет: по этому списку сбрасывается кеш ответов.
    #[tokio::test]
    async fn test_grep_code_unreadable_row_dependent_files() {
        use search_support::{search_scope, SearchBudget};
        let storage = Storage::open_in_memory().unwrap();
        for path in ["/a.py", "/b.py"] {
            let id = storage
                .upsert_file(&make_file_full(path, "python", 1))
                .unwrap();
            storage
                .upsert_file_content(id, "needle = 1\n", 4096)
                .unwrap();
        }
        let scan = || async {
            search_scope(
                SearchBudget::UNLIMITED,
                std::time::Duration::from_secs(60),
                10,
                async {
                    storage.grep_code_filtered_budgeted(
                        "needle",
                        None,
                        None,
                        10,
                        0,
                        1 << 20,
                        SearchBudget::UNLIMITED,
                        0,
                    )
                },
            )
            .await
        };
        storage
            .conn()
            .execute(
                "UPDATE file_contents SET content_blob = 'not a blob' WHERE file_id = \
                 (SELECT id FROM files WHERE path = '/b.py')",
                [],
            )
            .unwrap();
        let (result, usage) = scan().await;
        assert!(result.is_err());
        assert_eq!(usage.files, 1);
        assert_eq!(usage.dependent_files, vec!["/a.py", "/b.py"]);

        storage
            .conn()
            .execute(
                "UPDATE files SET path = X'2F622E7079' WHERE path = '/b.py'",
                [],
            )
            .unwrap();
        let (result, usage) = scan().await;
        assert!(result.is_err());
        assert_eq!(usage.dependent_files, vec!["/a.py"]);
    }

    /// M-10 для grep_code: то же на содержимом code-файла.
    #[test]
    fn test_grep_code_line_anchor_matches_inner_line() {
        let storage = Storage::open_in_memory().unwrap();
        let id = storage
            .upsert_file(&make_file_full("/a.py", "python", 4))
            .unwrap();
        storage
            .upsert_file_content(id, "import os\n\ndef bar():\n    return 1\n", 4096)
            .unwrap();

        let (m, _, _) = storage
            .grep_code_filtered(r"^def bar", None, None, 100, 0, 1_000_000)
            .unwrap();
        assert_eq!(
            m.len(),
            1,
            "^ должен совпадать с началом строки, а не файла"
        );
        assert_eq!(m[0].line, 3);
    }

    /// H-2 для grep_code: файл с окончаниями строк CRLF. Якорь конца строки
    /// раньше не совпадал — отсев применял выражение к тексту целиком, где перед
    /// переводом строки стоит возврат каретки, и файл отбрасывался до обхода.
    /// Тест обязан быть именно на CRLF: на LF дефект не воспроизводится.
    #[test]
    fn test_grep_code_end_anchor_on_crlf_file() {
        let storage = Storage::open_in_memory().unwrap();
        let id = storage
            .upsert_file(&make_file_full("/crlf.rs", "rust", 4))
            .unwrap();
        storage
            .upsert_file_content(
                id,
                "use std::sync::Arc;\r\n\r\nfn bar() {\r\n    let x = 1;\r\n}\r\n",
                4096,
            )
            .unwrap();

        let (m, _, _) = storage
            .grep_code_filtered(r"^use std::sync::Arc;$", None, None, 100, 0, 1_000_000)
            .unwrap();
        assert_eq!(m.len(), 1, "$ обязан совпадать и в файле с CRLF");
        assert_eq!(m[0].line, 1);

        // Якорь начала строки на CRLF тоже работает (проверяем обе стороны).
        let (m2, _, _) = storage
            .grep_code_filtered(r"^fn bar\(\) \{$", None, None, 100, 0, 1_000_000)
            .unwrap();
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].line, 3);
    }

    /// Метка порядка байтов в начале файла — не часть текста. Модули и XML
    /// выгрузки 1С начинаются с U+FEFF; пока метка оставалась первым символом
    /// первой строки, якорь `^` на этой строке не совпадал, а `read_file`
    /// отдавал её в начале содержимого. Проверяются оба хранилища: код и текст.
    #[test]
    fn test_bom_is_not_part_of_grep_and_read_file_text() {
        let storage = Storage::open_in_memory().unwrap();
        let code_id = storage
            .upsert_file(&make_file_full("/Module.bsl", "bsl", 3))
            .unwrap();
        storage
            .upsert_file_content(
                code_id,
                "\u{feff}#Если Сервер Тогда\r\nПроцедура А()\r\nКонецПроцедуры\r\n",
                4096,
            )
            .unwrap();
        let text_id = storage
            .upsert_file(&make_file_full("/Rights.xml", "xml", 2))
            .unwrap();
        storage
            .insert_text_file(&TextFileRecord {
                id: None,
                file_id: text_id,
                content: "\u{feff}<?xml version=\"1.0\"?>\n<Rights/>\n".to_string(),
            })
            .unwrap();

        let (code, _, _) = storage
            .grep_code_filtered(r"^#Если Сервер", None, None, 100, 1, 1_000_000)
            .unwrap();
        assert_eq!(code.len(), 1, "^ обязан совпадать на первой строке с BOM");
        assert_eq!(code[0].line, 1);
        assert_eq!(code[0].content, "#Если Сервер Тогда");
        assert_eq!(code[0].context[0].content, "#Если Сервер Тогда");

        let (text, _, _) = storage
            .grep_text_filtered(r"^<\?xml", None, None, 100, 0, 1_000_000)
            .unwrap();
        assert_eq!(text.len(), 1, "^ обязан совпадать на первой строке с BOM");
        assert_eq!(text[0].line, 1);
        assert_eq!(text[0].content, "<?xml version=\"1.0\"?>");

        let read = |path: &str| {
            storage
                .read_file_text(
                    path,
                    ReadFileOptions::new(None, None, 1000, 1_000_000, 10_000_000, None),
                )
                .unwrap()
                .unwrap()
                .content
        };
        assert!(read("/Module.bsl").starts_with("#Если Сервер Тогда"));
        assert!(read("/Rights.xml").starts_with("<?xml"));
    }

    /// M-10 для grep_body: тела отсеиваются SQL-условием `body REGEXP`, и оно
    /// тоже обязано понимать якоря построчно — иначе тело не дойдёт до обхода.
    #[test]
    fn test_grep_body_line_anchor_matches_inner_line() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/m.py", "python", 10))
            .unwrap();
        storage
            .insert_functions(&[make_function(file_id, "foo")])
            .unwrap();

        // Тело make_function: "def foo(x, y):\n    return x + y"
        let m = storage
            .grep_body(None, Some(r"^    return x"), None, 100)
            .unwrap();
        assert_eq!(m.len(), 1, "^ должен совпадать с началом строки тела");
    }

    /// Заданы и `pattern`, и `regex`: тело отбирает `pattern`, и строки называет он же.
    /// Раньше строки искало выражение, и находка приходила без номеров.
    #[test]
    fn test_grep_body_lines_follow_the_selecting_criterion() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/m.py", "python", 10))
            .unwrap();
        storage
            .insert_functions(&[make_function(file_id, "foo")])
            .unwrap();

        // Тело make_function: "def foo(x, y):\n    return x + y"
        for regex in ["нет такого", "def foo"] {
            let plain = storage
                .grep_body(Some("return"), Some(regex), None, 100)
                .unwrap();
            let (with_options, _) = storage
                .grep_body_with_options(GrepBodyOptions {
                    pattern: Some("return"),
                    regex_pattern: Some(regex),
                    language: None,
                    path_glob: None,
                    limit: 100,
                    offset: 0,
                    context_lines: 0,
                    max_total_bytes: 1_000_000,
                })
                .unwrap();
            for found in [plain, with_options] {
                assert_eq!(found.len(), 1, "{regex}");
                assert_eq!(found[0].match_lines, [found[0].line_start + 1], "{regex}");
            }
        }
    }

    /// H-2 для grep_body: тело с окончаниями строк CRLF. Отсев идёт SQL-условием
    /// `body REGEXP` по телу целиком, и до правки якорь конца строки там не
    /// совпадал — тело выбрасывалось, поиск молча давал ноль.
    #[test]
    fn test_grep_body_end_anchor_on_crlf_body() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/m.py", "python", 10))
            .unwrap();
        let mut f = make_function(file_id, "foo");
        f.body = "def foo(x, y):\r\n    return x + y\r\n".to_string();
        storage.insert_functions(&[f]).unwrap();

        let m = storage
            .grep_body(None, Some(r"^    return x \+ y$"), None, 100)
            .unwrap();
        assert_eq!(m.len(), 1, "$ обязан совпадать и в теле с CRLF");
    }

    /// Отсев тел читает текст без копии: переводы строк, NULL и негодный UTF-8
    /// ведут себя так же, как при чтении в `String`.
    #[test]
    fn test_regexp_reads_text_without_copy() {
        let conn = Connection::open_in_memory().unwrap();
        register_sql_functions(&conn).unwrap();
        let check = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, bool>(0));
        assert!(
            check("SELECT 'Возврат Истина;' || char(13, 10) || 'х' REGEXP 'Истина;$'").unwrap()
        );
        assert!(!check("SELECT 'Возврат Истина;' REGEXP 'Ложь'").unwrap());
        // Одиночный возврат каретки остаётся на месте.
        assert!(check("SELECT 'а' || char(13) || 'б' REGEXP 'а\\rб'").unwrap());
        assert!(check("SELECT CAST(x'D0' AS TEXT) REGEXP 'а'").is_err());
        assert!(check("SELECT NULL REGEXP 'а'").is_err());
        assert!(check("SELECT x'D0B0' REGEXP 'а'").is_err());
    }

    /// Подстрока с кириллицей в другом регистре. Отсев стоял на LIKE, а он
    /// игнорирует регистр только у латиницы: тело выбрасывалось до построчного
    /// обхода, хотя обход регистр приводит целиком. Поиск молча давал ноль.
    #[test]
    fn test_grep_body_pattern_ignores_cyrillic_case() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/m.bsl", "bsl", 10))
            .unwrap();
        let mut f = make_function(file_id, "Проверка");
        f.body = "Процедура Проверка()\n    Если ЗначениеЗаполнено(Ссылка) Тогда\n    КонецЕсли;\nКонецПроцедуры".to_string();
        storage.insert_functions(&[f]).unwrap();

        let m = storage
            .grep_body(Some("значениезаполнено"), None, None, 100)
            .unwrap();
        assert_eq!(m.len(), 1, "подстрока обязана находиться в любом регистре");
        assert!(
            !m[0].match_lines.is_empty(),
            "построчный обход обязан подтвердить совпадение, а не отдать пустые строки"
        );
    }

    /// Подстрока остаётся подстрокой: особые знаки регулярных выражений в ней
    /// экранируются. Без экранирования `Значение(` — незакрытая группа (поиск
    /// упал бы с ошибкой), а `Итого*2` означало бы «Итог, сколько угодно о, 2»
    /// и мимо буквального текста прошло бы.
    #[test]
    fn test_grep_body_pattern_is_literal() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/m.bsl", "bsl", 10))
            .unwrap();
        let mut f = make_function(file_id, "Расчёт");
        f.body =
            "Процедура Расчёт()\n    Если Значение(Итого*2) Тогда\n    КонецЕсли;\nКонецПроцедуры"
                .to_string();
        storage.insert_functions(&[f]).unwrap();

        let m = storage
            .grep_body(Some("Значение("), None, None, 100)
            .unwrap();
        assert_eq!(
            m.len(),
            1,
            "незакрытая скобка в подстроке не должна ронять поиск"
        );

        let m = storage.grep_body(Some("Итого*2"), None, None, 100).unwrap();
        assert_eq!(m.len(), 1, "звёздочка в подстроке — обычный символ");
    }

    #[test]
    fn test_grep_text_with_context() {
        let storage = Storage::open_in_memory().unwrap();
        let id = storage
            .upsert_file(&make_file_full("/log.txt", "text", 5))
            .unwrap();
        storage
            .insert_text_file(&TextFileRecord {
                id: None,
                file_id: id,
                content: "a\nb\nFOUND\nd\ne".to_string(),
            })
            .unwrap();
        let (m, _truncated, _) = storage
            .grep_text_filtered(r"FOUND", None, None, 100, 1, 1_000_000)
            .unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].context.len(), 3); // строки 2, 3, 4
        assert_eq!(m[0].context[0].line, 2);
        assert_eq!(m[0].context[0].content, "b");
        assert_eq!(m[0].context[1].line, 3);
        assert_eq!(m[0].context[2].line, 4);
    }

    #[test]
    fn test_grep_text_path_glob_filters() {
        let storage = Storage::open_in_memory().unwrap();
        let id1 = storage
            .upsert_file(&make_file_full("/a.yaml", "yaml", 1))
            .unwrap();
        let id2 = storage
            .upsert_file(&make_file_full("/b.json", "json", 1))
            .unwrap();
        storage
            .insert_text_file(&TextFileRecord {
                id: None,
                file_id: id1,
                content: "key: 42".into(),
            })
            .unwrap();
        storage
            .insert_text_file(&TextFileRecord {
                id: None,
                file_id: id2,
                content: "{\"key\": 42}".into(),
            })
            .unwrap();
        let (m, _truncated, _) = storage
            .grep_text_filtered(r"42", Some("*.yaml"), None, 100, 0, 1_000_000)
            .unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].path, "/a.yaml");
    }

    #[test]
    fn test_grep_text_truncated_flag() {
        let storage = Storage::open_in_memory().unwrap();
        let id = storage
            .upsert_file(&make_file_full("/many.txt", "text", 5))
            .unwrap();
        storage
            .insert_text_file(&TextFileRecord {
                id: None,
                file_id: id,
                content: "x\nx\nx\nx\nx".to_string(),
            })
            .unwrap();
        // limit=2 при 5 совпадениях → результат обрезан, truncated=true
        let (m, truncated, _) = storage
            .grep_text_filtered(r"x", None, None, 2, 0, 1_000_000)
            .unwrap();
        assert_eq!(m.len(), 2);
        assert!(truncated);
    }

    #[test]
    fn test_grep_body_with_options_context() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/code.py", "python", 30))
            .unwrap();
        let mut fr = make_function(file_id, "do_thing");
        fr.line_start = 10;
        fr.line_end = 14;
        fr.body = "def do_thing():\n    target = 1\n    other = 2\n    return target".to_string();
        storage.insert_functions(&[fr]).unwrap();

        let (m, truncated) = storage
            .grep_body_with_options(GrepBodyOptions {
                pattern: Some("target"),
                regex_pattern: None,
                language: None,
                path_glob: None,
                limit: 1,
                offset: 0,
                context_lines: 1,
                max_total_bytes: 1_000_000,
            })
            .unwrap();
        assert_eq!(m.len(), 1);
        assert!(!truncated);
        assert_eq!(m[0].name, "do_thing");
        assert!(!m[0].match_lines.is_empty());
        assert!(
            !m[0].context.is_empty(),
            "context_lines=1 должен дать контекст"
        );

        let other_id = storage
            .upsert_file(&make_file_full("/other.py", "python", 30))
            .unwrap();
        let mut other = make_function(other_id, "other");
        other.body = "def other():\n    return target".to_string();
        storage.insert_functions(&[other]).unwrap();

        for (path_glob, max_total_bytes, expected_len, expected_truncated) in [
            (None, 1_000_000, 1, true),
            (Some("/code.py"), 1_000_000, 1, false),
            (Some("/code.py"), 1, 0, true),
            (Some("/absent.py"), 1_000_000, 0, false),
        ] {
            let (matches, truncated) = storage
                .grep_body_with_options(GrepBodyOptions {
                    pattern: Some("target"),
                    regex_pattern: None,
                    language: None,
                    path_glob,
                    limit: 1,
                    offset: 0,
                    context_lines: 0,
                    max_total_bytes,
                })
                .unwrap();
            assert_eq!(matches.len(), expected_len);
            assert_eq!(truncated, expected_truncated);
        }
    }

    #[test]
    fn test_get_path_by_file_id() {
        let storage = Storage::open_in_memory().unwrap();
        let id = storage
            .upsert_file(&make_file_full("/some/path.py", "python", 1))
            .unwrap();
        let p = storage.get_path_by_file_id(id).unwrap();
        assert_eq!(p, Some("/some/path.py".to_string()));
        let none = storage.get_path_by_file_id(99999).unwrap();
        assert_eq!(none, None);
    }

    // ── Phase 2 (v0.8.0) тесты: file_contents + zstd ──────────────────────────

    // ── upsert / read / has ────────────────────────────────────────────────────

    /// Базовый round-trip: запись → zstd-сжатие → чтение → распаковка.
    /// Содержимое должно вернуться без изменений.
    #[test]
    fn test_upsert_file_content_round_trip() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/src/app.py", "python", 5))
            .unwrap();

        storage
            .upsert_file_content(file_id, "hello world", 1024)
            .unwrap();

        let result = storage.read_file_content(file_id).unwrap();
        assert_eq!(
            result,
            Some((Some("hello world".to_string()), false)),
            "ожидается нормальная запись с разжатым content"
        );
        assert!(
            storage.has_file_content(file_id).unwrap(),
            "has_file_content должен вернуть true"
        );
    }

    /// Если content длиннее max_size_bytes — должна создаться oversize-запись.
    #[test]
    fn test_upsert_file_content_oversize() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/big.py", "python", 1000))
            .unwrap();

        // 100 байт > 50 байт лимита → oversize
        let big_content: String = "x".repeat(100);
        storage
            .upsert_file_content(file_id, &big_content, 50)
            .unwrap();

        let result = storage.read_file_content(file_id).unwrap();
        assert_eq!(
            result,
            Some((None, true)),
            "ожидается oversize-запись: (None, true)"
        );
        assert!(
            storage.has_file_content(file_id).unwrap(),
            "has_file_content должен быть true даже для oversize"
        );
    }

    /// Повторный upsert на тот же file_id должен заменить предыдущую запись
    /// (INSERT OR REPLACE). read_file_content отдаёт второй content.
    #[test]
    fn test_upsert_file_content_idempotent_replace() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/mod.py", "python", 10))
            .unwrap();

        storage
            .upsert_file_content(file_id, "first content", 4096)
            .unwrap();
        storage
            .upsert_file_content(file_id, "second content", 4096)
            .unwrap();

        let result = storage.read_file_content(file_id).unwrap();
        assert_eq!(
            result,
            Some((Some("second content".to_string()), false)),
            "второй upsert должен заменить первый"
        );
    }

    /// Для file_id, у которого нет записи в file_contents, read_file_content
    /// должен вернуть None (переходное состояние — backfill ещё не дошёл).
    #[test]
    fn test_read_file_content_missing_returns_none() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/norecord.py", "python", 5))
            .unwrap();

        // Запись в files есть, но file_contents — нет
        let result = storage.read_file_content(file_id).unwrap();
        assert!(result.is_none(), "нет записи в file_contents → None");

        assert!(
            !storage.has_file_content(file_id).unwrap(),
            "has_file_content должен быть false"
        );
    }

    // ── delete ─────────────────────────────────────────────────────────────────

    /// После delete_file_content запись исчезает — read возвращает None, has = false.
    #[test]
    fn test_delete_file_content_removes_entry() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/del.py", "python", 3))
            .unwrap();
        storage
            .upsert_file_content(file_id, "some code", 4096)
            .unwrap();
        assert!(storage.has_file_content(file_id).unwrap());

        storage.delete_file_content(file_id).unwrap();

        assert!(
            storage.read_file_content(file_id).unwrap().is_none(),
            "после delete read_file_content должен вернуть None"
        );
        assert!(
            !storage.has_file_content(file_id).unwrap(),
            "после delete has_file_content должен быть false"
        );
    }

    // ── get_file_id_by_path ────────────────────────────────────────────────────

    /// get_file_id_by_path: путь есть → Some(id), нет → None.
    #[test]
    fn test_get_file_id_by_path_found_and_missing() {
        let storage = Storage::open_in_memory().unwrap();
        let id = storage
            .upsert_file(&make_file_full("/exists.py", "python", 1))
            .unwrap();

        let found = storage.get_file_id_by_path("/exists.py").unwrap();
        assert_eq!(found, Some(id), "путь есть — должен вернуть правильный id");

        let missing = storage.get_file_id_by_path("/missing.py").unwrap();
        assert!(missing.is_none(), "пути нет — должен вернуть None");
    }

    // ── has_text_file ─────────────────────────────────────────────────────────

    /// has_text_file: true для файлов с записью в text_files, false без неё.
    #[test]
    fn test_has_text_file_true_for_text_files() {
        let storage = Storage::open_in_memory().unwrap();
        let text_id = storage
            .upsert_file(&make_file_full("/readme.md", "markdown", 10))
            .unwrap();
        let code_id = storage
            .upsert_file(&make_file_full("/lib.rs", "rust", 20))
            .unwrap();

        storage
            .insert_text_file(&TextFileRecord {
                id: None,
                file_id: text_id,
                content: "# README\n".to_string(),
            })
            .unwrap();

        assert!(
            storage.has_text_file(text_id).unwrap(),
            "text-файл с записью в text_files → true"
        );
        assert!(
            !storage.has_text_file(code_id).unwrap(),
            "code-файл без записи в text_files → false"
        );
    }

    // ── migrate_v5: перенос text_files → text_contents (zstd) + contentless FTS ──

    /// Проверяет САМУ ветку переноса migrate_v5 (её не задевают тесты на свежих
    /// БД — там переносить нечего): создаём СТАРУЮ схему (text_files +
    /// external-content fts_text_files), наполняем, запускаем migrate_v5 и
    /// проверяем, что текст перенесён в сжатый text_contents, старая таблица
    /// удалена, а contentless-указатель ищет по rowid=file_id. Это тот код,
    /// который побежит по живым базам при первом старте новой версии.
    #[test]
    fn test_migrate_v5_transforms_old_text_files() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        // Старая схема: text_files (сырой TEXT) + external-content указатель.
        conn.execute_batch(
            "CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE text_files(
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 file_id INTEGER NOT NULL,
                 content TEXT NOT NULL DEFAULT '');
             CREATE VIRTUAL TABLE fts_text_files USING fts5(
                 content, content='text_files', content_rowid='id');
             INSERT INTO files(id, path) VALUES (1, 'a.xml'), (2, 'b.yaml');
             INSERT INTO text_files(file_id, content)
                 VALUES (1, 'привет мир контрагент'),
                        (2, 'key: value номенклатура');
             INSERT INTO fts_text_files(fts_text_files) VALUES('rebuild');",
        )
        .unwrap();

        crate::storage::schema::migrate_v5(&conn).unwrap();

        // Старая таблица удалена.
        assert!(
            conn.prepare("SELECT 1 FROM text_files LIMIT 0").is_err(),
            "text_files должен быть удалён после миграции"
        );
        // Весь текст перенесён в text_contents.
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM text_contents", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "оба text-файла должны попасть в text_contents");
        // Контент сжат и корректно разжимается.
        let blob: Vec<u8> = conn
            .query_row(
                "SELECT content_blob FROM text_contents WHERE file_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let txt = String::from_utf8(zstd::decode_all(&blob[..]).unwrap()).unwrap();
        assert_eq!(txt, "привет мир контрагент");
        // Указатель стал contentless и ищет (rowid = file_id).
        let hit: i64 = conn
            .query_row(
                "SELECT ft.rowid FROM fts_text_files ft \
                 WHERE fts_text_files MATCH 'номенклатура'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hit, 2, "MATCH должен вернуть rowid=file_id второго файла");
        // Новый указатель именно contentless (в DDL нет content='text_files').
        let ddl: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'fts_text_files'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !ddl.contains("content='text_files'"),
            "указатель должен стать contentless, DDL={ddl}"
        );
        // Идемпотентность: повторный вызов — no-op, без дублей.
        crate::storage::schema::migrate_v5(&conn).unwrap();
        let n2: i64 = conn
            .query_row("SELECT COUNT(*) FROM text_contents", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n2, 2, "повторная миграция не должна дублировать");
    }

    // ── read_file_text для code-файлов (Phase 2) ───────────────────────────────

    /// Нормальный case: code-файл с записью в file_contents → category="code",
    /// content правильно разжат, oversize=false.
    #[test]
    fn test_read_file_text_for_code_returns_decoded() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/src/utils.py", "python", 3))
            .unwrap();
        let source = "def hello():\n    pass\n# конец";
        storage.upsert_file_content(file_id, source, 4096).unwrap();

        let r = storage
            .read_file_text(
                "/src/utils.py",
                ReadFileOptions::new(None, None, 1000, 1_000_000, 10_000_000, None),
            )
            .unwrap()
            .expect("файл должен существовать");

        assert_eq!(r.category, "code");
        assert_eq!(r.content, source);
        assert!(!r.oversize, "нормальная запись → oversize=false");
        assert!(r.hint.is_none(), "нормальная запись → hint отсутствует");
    }

    /// Oversize case: уведомление через oversize=true и заполненный hint.
    /// При указанном size_limit_bytes hint содержит числовые размеры.
    #[test]
    fn test_read_file_text_for_code_oversize_returns_hint() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/huge.bsl", "bsl", 500))
            .unwrap();
        // Устанавливаем file_size = 200 через update_file_metadata, чтобы hint мог показать размер
        storage
            .update_file_metadata("/huge.bsl", 1714305600, 200)
            .unwrap();

        // content 100 байт > лимит 50
        let big: String = "a".repeat(100);
        storage.upsert_file_content(file_id, &big, 50).unwrap();

        // С явным size_limit_bytes — hint должен содержать оба числа
        let r = storage
            .read_file_text(
                "/huge.bsl",
                ReadFileOptions::new(None, None, 1000, 1_000_000, 10_000_000, Some(50)),
            )
            .unwrap()
            .expect("файл должен существовать");

        assert_eq!(r.category, "code");
        assert!(r.content.is_empty(), "oversize — content пустой");
        assert!(r.oversize, "oversize → true");
        let hint = r.hint.expect("hint должен быть заполнен");
        assert!(
            hint.contains("200") && hint.contains("50"),
            "hint должен содержать file_size=200 и size_limit=50, получили: {hint}"
        );

        // Без size_limit_bytes — hint всё равно Some (общая формулировка)
        let r2 = storage
            .read_file_text(
                "/huge.bsl",
                ReadFileOptions::new(None, None, 1000, 1_000_000, 10_000_000, None),
            )
            .unwrap()
            .expect("файл должен существовать");
        assert!(r2.oversize);
        assert!(r2.hint.is_some(), "hint должен быть и без size_limit_bytes");
    }

    /// Переходное состояние v0.7.x→v0.8.0: файл в files есть, но в file_contents
    /// записи нет (backfill ещё не дошёл). read_file_text → category="code",
    /// content пустой, oversize=false, hint содержит слово "backfill".
    #[test]
    fn test_read_file_text_for_code_no_record_returns_transitional_hint() {
        let storage = Storage::open_in_memory().unwrap();
        // Файл только в files — file_contents пустой
        storage
            .upsert_file(&make_file_full("/old.py", "python", 20))
            .unwrap();

        let r = storage
            .read_file_text(
                "/old.py",
                ReadFileOptions::new(None, None, 1000, 1_000_000, 10_000_000, None),
            )
            .unwrap()
            .expect("файл должен существовать");

        assert_eq!(r.category, "code");
        assert!(r.content.is_empty(), "нет записи → content пустой");
        assert!(!r.oversize, "нет записи ≠ oversize");
        let hint = r.hint.expect("переходное состояние должно давать hint");
        assert!(
            hint.to_lowercase().contains("backfill"),
            "hint должен упоминать backfill, получили: {hint}"
        );
    }

    // ── stat_file_meta с oversize (Phase 2) ───────────────────────────────────

    /// stat_file для code-файла с oversize → category="code", oversize=Some(true).
    #[test]
    fn test_stat_file_for_code_with_oversize() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/heavy.rs", "rust", 200))
            .unwrap();
        // Запись oversize: content 100 байт > лимит 10
        let big: String = "r".repeat(100);
        storage.upsert_file_content(file_id, &big, 10).unwrap();

        let r = storage.stat_file_meta("/heavy.rs").unwrap();
        assert!(r.exists);
        assert_eq!(r.category.as_deref(), Some("code"));
        assert_eq!(
            r.oversize,
            Some(true),
            "oversize-запись → oversize=Some(true)"
        );
    }

    /// stat_file для обычного code-файла (нормальная запись) → oversize=Some(false).
    #[test]
    fn test_stat_file_for_code_normal_oversize_false() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/small.rs", "rust", 10))
            .unwrap();
        storage
            .upsert_file_content(file_id, "fn main() {}", 4096)
            .unwrap();

        let r = storage.stat_file_meta("/small.rs").unwrap();
        assert!(r.exists);
        assert_eq!(r.category.as_deref(), Some("code"));
        assert_eq!(
            r.oversize,
            Some(false),
            "нормальная запись → oversize=Some(false)"
        );
    }

    /// stat_file для text-файла → category="text", oversize=None (поле не заполняется).
    #[test]
    fn test_stat_file_for_text_no_oversize() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/config.yaml", "yaml", 20))
            .unwrap();
        storage
            .insert_text_file(&TextFileRecord {
                id: None,
                file_id,
                content: "key: value\n".to_string(),
            })
            .unwrap();

        let r = storage.stat_file_meta("/config.yaml").unwrap();
        assert!(r.exists);
        assert_eq!(r.category.as_deref(), Some("text"));
        assert!(
            r.oversize.is_none(),
            "для text-файлов oversize не заполняется: {:?}",
            r.oversize
        );
    }

    // ── grep_code_filtered ────────────────────────────────────────────────────

    /// Базовый поиск: паттерн есть в одном из двух файлов → один матч.
    #[test]
    fn test_grep_code_finds_pattern() {
        let storage = Storage::open_in_memory().unwrap();
        let id1 = storage
            .upsert_file(&make_file_full("/a.py", "python", 3))
            .unwrap();
        let id2 = storage
            .upsert_file(&make_file_full("/b.py", "python", 3))
            .unwrap();

        storage
            .upsert_file_content(id1, "def foo():\n    specific_word\n", 4096)
            .unwrap();
        storage
            .upsert_file_content(id2, "def bar():\n    nothing_here\n", 4096)
            .unwrap();

        let (m, _truncated, _) = storage
            .grep_code_filtered("specific_word", None, None, 100, 0, 1_000_000)
            .unwrap();
        assert_eq!(m.len(), 1, "только один файл должен совпасть");
        assert_eq!(m[0].path, "/a.py");
    }

    /// Oversize-файлы должны пропускаться — content у них не сохранён.
    #[test]
    fn test_grep_code_skips_oversize() {
        let storage = Storage::open_in_memory().unwrap();
        let id1 = storage
            .upsert_file(&make_file_full("/normal.py", "python", 3))
            .unwrap();
        let id2 = storage
            .upsert_file(&make_file_full("/giant.py", "python", 10000))
            .unwrap();

        // Нормальный файл содержит паттерн
        storage
            .upsert_file_content(id1, "TARGET_PATTERN in normal file", 4096)
            .unwrap();
        // Oversize-запись: content не сохранён (лимит 1 байт)
        storage
            .upsert_file_content(id2, "TARGET_PATTERN in oversize", 1)
            .unwrap();

        let (m, _truncated, _) = storage
            .grep_code_filtered("TARGET_PATTERN", None, None, 100, 0, 1_000_000)
            .unwrap();
        assert_eq!(m.len(), 1, "oversize-файл должен быть пропущен");
        assert_eq!(m[0].path, "/normal.py");
    }

    /// path_glob сужает поиск до подходящих путей.
    #[test]
    fn test_grep_code_path_glob_filter() {
        let storage = Storage::open_in_memory().unwrap();
        let id1 = storage
            .upsert_file(&make_file_full("/src/match.py", "python", 2))
            .unwrap();
        let id2 = storage
            .upsert_file(&make_file_full("/test/no_match.py", "python", 2))
            .unwrap();

        storage
            .upsert_file_content(id1, "NEEDLE found here", 4096)
            .unwrap();
        storage
            .upsert_file_content(id2, "NEEDLE found here too", 4096)
            .unwrap();

        // Ищем только в /src/
        let (m, _truncated, _) = storage
            .grep_code_filtered("NEEDLE", Some("/src/*"), None, 100, 0, 1_000_000)
            .unwrap();
        assert_eq!(m.len(), 1, "glob должен ограничить поиск до /src/");
        assert_eq!(m[0].path, "/src/match.py");
    }

    /// context_lines возвращает строки до и после совпадения.
    #[test]
    fn test_grep_code_context_lines() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&make_file_full("/ctx.py", "python", 5))
            .unwrap();
        // Совпадение на 3-й строке из 5
        storage
            .upsert_file_content(file_id, "before1\nbefore2\nMATCH\nafter1\nafter2", 4096)
            .unwrap();

        let (m, _truncated, _) = storage
            .grep_code_filtered("MATCH", None, None, 100, 1, 1_000_000)
            .unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].line, 3, "MATCH на строке 3");
        // context_lines=1: строки 2, 3, 4
        assert_eq!(
            m[0].context.len(),
            3,
            "должно быть 3 строки контекста (до, матч, после)"
        );
        let lines: Vec<usize> = m[0].context.iter().map(|c| c.line).collect();
        assert!(lines.contains(&2), "должна быть строка 2");
        assert!(lines.contains(&3), "должна быть строка 3");
        assert!(lines.contains(&4), "должна быть строка 4");
    }

    /// limit ограничивает количество возвращаемых результатов.
    #[test]
    fn test_grep_code_respects_limit() {
        let storage = Storage::open_in_memory().unwrap();
        // Создаём 5 файлов с паттерном
        for i in 0..5 {
            let path = format!("/file{}.py", i);
            let file_id = storage
                .upsert_file(&make_file_full(&path, "python", 1))
                .unwrap();
            storage
                .upsert_file_content(file_id, &format!("COMMON_PATTERN in file {}", i), 4096)
                .unwrap();
        }

        let (m, truncated, _) = storage
            .grep_code_filtered("COMMON_PATTERN", None, None, 2, 0, 1_000_000)
            .unwrap();
        assert_eq!(m.len(), 2, "limit=2 должен вернуть ровно 2 результата");
        assert!(
            truncated,
            "при достижении лимита truncated должен быть true"
        );
    }

    // ── migrate_v4 идемпотентность ────────────────────────────────────────────

    /// migrate_v4 должна быть идемпотентной: второй вызов не должен давать ошибку,
    /// и в таблицу можно писать после любого количества вызовов.
    #[test]
    fn test_migrate_v4_idempotent() {
        use crate::storage::schema;
        let storage = Storage::open_in_memory().unwrap();
        let conn = storage.conn();

        // Повторный вызов не должен ломаться (CREATE TABLE IF NOT EXISTS)
        schema::migrate_v4(conn).unwrap();

        // Убеждаемся что таблица рабочая после повторного вызова
        conn.execute(
            "INSERT INTO files (path, content_hash, language) VALUES ('/t.py', 'h', 'python')",
            [],
        )
        .unwrap();
        let file_id: i64 = conn
            .query_row("SELECT id FROM files WHERE path = '/t.py'", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO file_contents (file_id, content_blob, oversize) VALUES (?1, NULL, 1)",
            rusqlite::params![file_id],
        )
        .unwrap();

        let oversize: i64 = conn
            .query_row(
                "SELECT oversize FROM file_contents WHERE file_id = ?1",
                rusqlite::params![file_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            oversize, 1,
            "после идемпотентных вызовов таблица должна работать"
        );
    }

    // ── Номер версии данных ──────────────────────────────────────────────────

    /// Свежая база номера не содержит: он читается как 0, и база объявляется
    /// собранной прежней версией.
    #[test]
    fn data_version_на_свежей_базе_ноль_и_устаревшая() {
        let storage = Storage::open_in_memory().unwrap();
        assert_eq!(storage.data_version(), 0, "номера в базе ещё нет");
        let status = storage.data_version_status();
        assert_eq!(status.built, 0);
        assert_eq!(status.current, Storage::INDEX_DATA_VERSION);
        assert!(status.stale, "база без номера собрана прежней версией");
    }

    /// Записанный номер читается обратно и снимает признак устаревания, а
    /// повторная запись не плодит строк в `index_state`.
    #[test]
    fn data_version_пишется_обратно_и_без_дублей() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .set_data_version(Storage::INDEX_DATA_VERSION)
            .unwrap();
        assert_eq!(storage.data_version(), Storage::INDEX_DATA_VERSION);
        assert!(!storage.data_version_status().stale);

        storage
            .set_data_version(Storage::INDEX_DATA_VERSION)
            .unwrap();
        let rows: i64 = storage
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM index_state WHERE key = ?1",
                params![Storage::DATA_VERSION_KEY],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1, "повторная запись перезаписывает ту же строку");
    }

    /// Нечисловое значение в базе читается как «номер не проставлен».
    #[test]
    fn data_version_нечисловое_значение_читается_как_ноль() {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .conn()
            .execute(
                "INSERT OR REPLACE INTO index_state (key, value) VALUES (?1, 'мусор')",
                params![Storage::DATA_VERSION_KEY],
            )
            .unwrap();
        assert_eq!(storage.data_version(), 0);
    }

    /// Флаг завершённости надстройки: отсутствие ключа — «завершена» (базы
    /// прежних версий и репо без надстройки), записанный `0` — «строится»
    /// (прогрессивная готовность закрывает extension-tools), `1` — снова готово.
    #[test]
    fn extras_build_complete_по_умолчанию_истина_и_переключается() {
        let storage = Storage::open_in_memory().unwrap();
        assert!(
            storage.extras_build_complete(),
            "без ключа слой считается завершённым"
        );

        storage.set_extras_build_complete(false).unwrap();
        assert!(!storage.extras_build_complete(), "снятый флаг виден");

        let rows: i64 = storage
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM index_state WHERE key = ?1",
                params![Storage::EXTRAS_BUILD_COMPLETE_KEY],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1, "флаг не плодит строк");

        storage.set_extras_build_complete(true).unwrap();
        assert!(storage.extras_build_complete(), "флаг возвращается");
    }

    /// Накопитель массовой записи: строки больше порога уходят несколькими
    /// многострочными INSERT, всё читается обратно целиком.
    #[test]
    fn write_accum_пишет_и_читает_многострочные_вставки() {
        let storage = Storage::open_in_memory().unwrap();
        let file_id = storage
            .upsert_file(&FileRecord {
                id: None,
                path: "m.bsl".to_string(),
                content_hash: "h".to_string(),
                language: "bsl".to_string(),
                lines_total: 1,
                indexed_at: "now".to_string(),
                mtime: None,
                file_size: None,
            })
            .unwrap();

        let mut accum = WriteAccum::default();
        storage.begin_batch().unwrap();
        for i in 0..600usize {
            accum
                .push_call(
                    &storage,
                    CallRecord {
                        id: None,
                        file_id,
                        caller: format!("caller{}", i),
                        callee: format!("callee{}", i),
                        line: i,
                    },
                )
                .unwrap();
        }
        for i in 0..160usize {
            accum
                .push_function(
                    &storage,
                    FunctionRecord {
                        id: None,
                        file_id,
                        path: None,
                        name: format!("fn{}", i),
                        qualified_name: None,
                        line_start: i,
                        line_end: i,
                        args: Some("()".to_string()),
                        return_type: None,
                        docstring: None,
                        body: format!("body{}", i),
                        is_async: i % 2 == 0,
                        node_hash: "n".to_string(),
                        override_type: None,
                        override_target: None,
                    },
                )
                .unwrap();
        }
        accum.flush(&storage).unwrap();
        storage.commit_batch().unwrap();

        let calls: i64 = storage
            .conn()
            .query_row("SELECT COUNT(*) FROM calls", [], |r| r.get(0))
            .unwrap();
        assert_eq!(calls, 600);
        let funcs: i64 = storage
            .conn()
            .query_row("SELECT COUNT(*) FROM functions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(funcs, 160);
        let async_flags: i64 = storage
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM functions WHERE is_async = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(async_flags, 80, "флаг is_async не потерялся");
    }
}
