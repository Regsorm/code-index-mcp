use std::time::{Duration, Instant};

/// SQL для создания индексов (отдельная константа, чтобы переиспользовать при rebuild)
pub const INDEXES_SQL: &str = "
CREATE INDEX IF NOT EXISTS idx_files_path         ON files(path);
CREATE INDEX IF NOT EXISTS idx_files_hash         ON files(content_hash);
CREATE INDEX IF NOT EXISTS idx_functions_name     ON functions(name);
CREATE INDEX IF NOT EXISTS idx_functions_name_nfc ON functions(unicode_nfc(name));
CREATE INDEX IF NOT EXISTS idx_functions_qname    ON functions(qualified_name);
CREATE INDEX IF NOT EXISTS idx_functions_file     ON functions(file_id);
CREATE INDEX IF NOT EXISTS idx_classes_name       ON classes(name);
CREATE INDEX IF NOT EXISTS idx_classes_file       ON classes(file_id);
CREATE INDEX IF NOT EXISTS idx_imports_module     ON imports(module);
CREATE INDEX IF NOT EXISTS idx_imports_name       ON imports(name);
CREATE INDEX IF NOT EXISTS idx_imports_file       ON imports(file_id);
CREATE INDEX IF NOT EXISTS idx_calls_caller       ON calls(caller);
CREATE INDEX IF NOT EXISTS idx_calls_callee       ON calls(callee);
CREATE INDEX IF NOT EXISTS idx_calls_file         ON calls(file_id);
CREATE INDEX IF NOT EXISTS idx_variables_name     ON variables(name);
CREATE INDEX IF NOT EXISTS idx_variables_file     ON variables(file_id);
";

/// SQL для создания FTS-триггеров (отдельная константа, чтобы переиспользовать при rebuild)
pub const TRIGGERS_SQL: &str = "
-- Триггеры синхронизации FTS: functions

CREATE TRIGGER IF NOT EXISTS fts_functions_insert
AFTER INSERT ON functions BEGIN
    INSERT INTO fts_functions(rowid, name, qualified_name, docstring, body)
    VALUES (new.id, new.name, new.qualified_name, new.docstring, new.body);
END;

CREATE TRIGGER IF NOT EXISTS fts_functions_delete
AFTER DELETE ON functions BEGIN
    INSERT INTO fts_functions(fts_functions, rowid, name, qualified_name, docstring, body)
    VALUES ('delete', old.id, old.name, old.qualified_name, old.docstring, old.body);
END;

CREATE TRIGGER IF NOT EXISTS fts_functions_update
AFTER UPDATE ON functions BEGIN
    INSERT INTO fts_functions(fts_functions, rowid, name, qualified_name, docstring, body)
    VALUES ('delete', old.id, old.name, old.qualified_name, old.docstring, old.body);
    INSERT INTO fts_functions(rowid, name, qualified_name, docstring, body)
    VALUES (new.id, new.name, new.qualified_name, new.docstring, new.body);
END;

-- Триггеры синхронизации FTS: classes

CREATE TRIGGER IF NOT EXISTS fts_classes_insert
AFTER INSERT ON classes BEGIN
    INSERT INTO fts_classes(rowid, name, docstring, body)
    VALUES (new.id, new.name, new.docstring, new.body);
END;

CREATE TRIGGER IF NOT EXISTS fts_classes_delete
AFTER DELETE ON classes BEGIN
    INSERT INTO fts_classes(fts_classes, rowid, name, docstring, body)
    VALUES ('delete', old.id, old.name, old.docstring, old.body);
END;

CREATE TRIGGER IF NOT EXISTS fts_classes_update
AFTER UPDATE ON classes BEGIN
    INSERT INTO fts_classes(fts_classes, rowid, name, docstring, body)
    VALUES ('delete', old.id, old.name, old.docstring, old.body);
    INSERT INTO fts_classes(rowid, name, docstring, body)
    VALUES (new.id, new.name, new.docstring, new.body);
END;

-- FTS text_files: триггеров НЕТ. Указатель fts_text_files стал contentless и
-- наполняется напрямую из Rust (storage::*), т.к. на contentless авто-синк
-- триггерами из таблицы-источника невозможен (delete требует старый текст —
-- он разжимается в Rust из text_contents).
";

/// Полная SQL-схема базы данных
pub const SQL_SCHEMA: &str = "
-- Основные таблицы

CREATE TABLE IF NOT EXISTS files (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    path         TEXT    NOT NULL UNIQUE,
    content_hash TEXT    NOT NULL,
    language     TEXT    NOT NULL,
    lines_total  INTEGER NOT NULL DEFAULT 0,
    indexed_at   TEXT    NOT NULL DEFAULT (datetime('now')),
    mtime        INTEGER,
    file_size    INTEGER
);

CREATE TABLE IF NOT EXISTS functions (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id        INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    name           TEXT    NOT NULL,
    qualified_name TEXT,
    line_start     INTEGER NOT NULL DEFAULT 0,
    line_end       INTEGER NOT NULL DEFAULT 0,
    args           TEXT,
    return_type    TEXT,
    docstring      TEXT,
    body           TEXT    NOT NULL DEFAULT '',
    is_async       INTEGER NOT NULL DEFAULT 0,
    node_hash      TEXT    NOT NULL DEFAULT '',
    override_type   TEXT,
    override_target TEXT
);

CREATE TABLE IF NOT EXISTS classes (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id    INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    name       TEXT    NOT NULL,
    line_start INTEGER NOT NULL DEFAULT 0,
    line_end   INTEGER NOT NULL DEFAULT 0,
    bases      TEXT,
    docstring  TEXT,
    body       TEXT    NOT NULL DEFAULT '',
    node_hash  TEXT    NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS imports (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    module  TEXT,
    name    TEXT,
    alias   TEXT,
    line    INTEGER NOT NULL DEFAULT 0,
    kind    TEXT    NOT NULL DEFAULT 'import'
);

CREATE TABLE IF NOT EXISTS calls (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    caller  TEXT    NOT NULL,
    callee  TEXT    NOT NULL,
    line    INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS variables (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    name    TEXT    NOT NULL,
    value   TEXT,
    line    INTEGER NOT NULL DEFAULT 0
);

-- Сырой текст text-файлов (yaml/md/json/xml/sh/...) хранится СЖАТО (zstd) в
-- таблице `text_contents` (создаётся в migrate_v5 по образцу `file_contents`
-- для кода). Отдельной таблицы `text_files` с несжатым TEXT больше нет —
-- содержимое лежит в `text_contents.content_blob` и разжимается в Rust.

-- FTS5 виртуальные таблицы для полнотекстового поиска

CREATE VIRTUAL TABLE IF NOT EXISTS fts_functions USING fts5(
    name,
    qualified_name,
    docstring,
    body,
    content='functions',
    content_rowid='id'
);

CREATE VIRTUAL TABLE IF NOT EXISTS fts_classes USING fts5(
    name,
    docstring,
    body,
    content='classes',
    content_rowid='id'
);

-- contentless (content=''): хранит только индекс слов, без копии текста.
-- rowid = files.id; наполняется напрямую из Rust при записи text_contents
-- (на contentless нет ни авто-триггеров, ни команды 'rebuild' из источника).
CREATE VIRTUAL TABLE IF NOT EXISTS fts_text_files USING fts5(
    content,
    content=''
);
";

/// Создать только таблицы и FTS-виртуальные таблицы БЕЗ индексов и триггеров.
///
/// Используется при массовой первичной загрузке — индексы создаются после INSERT,
/// что значительно ускоряет процесс (один проход вместо инкрементальных обновлений).
pub fn initialize_tables_only(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        PRAGMA journal_mode=WAL;
        PRAGMA synchronous=NORMAL;
        PRAGMA foreign_keys=ON;
        PRAGMA cache_size=-64000;
        PRAGMA mmap_size=268435456;
    ",
    )?;
    // Только таблицы + FTS-виртуальные таблицы — без INDEXES_SQL и TRIGGERS_SQL
    conn.execute_batch(SQL_SCHEMA)?;
    // Цепочку миграций зовём одной точкой — иначе этот путь снова начнёт
    // отставать от остальных, как это было с v4 и v5 (H-1).
    apply_all_migrations(conn)?;
    Ok(())
}

/// Вся цепочка миграций схемы — единая точка для ОБОИХ путей открытия базы.
///
/// Раньше набор перечислялся дважды: в [`initialize`] (новая база) и в
/// `Storage::open_auto` (существующая база, поднятая в память). Второй список
/// отставал — v4 (`file_contents`) и v5 (`text_contents` + текстовый полнотекстовый
/// поиск без хранения) туда так и не попали, и база, открытая этим путём,
/// оставалась без таблиц содержимого (H-1). Новая миграция добавляется здесь и
/// достаётся обоим путям сразу.
pub fn apply_all_migrations(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    migrate_v2(conn)?;
    migrate_v3(conn)?;
    migrate_v4(conn)?;
    migrate_v5(conn)?;
    migrate_v6(conn)?;
    migrate_v7(conn)?;
    migrate_v8(conn)?;
    migrate_v9(conn)?;
    Ok(())
}

/// Миграция v6: убрать колонку `files.ast_hash`.
///
/// Хеш дерева считался на каждый файл при каждой переиндексации (полный
/// рекурсивный обход плюс SHA-256 по каждому узлу), писался в эту колонку и не
/// участвовал ни в одном решении: «изменился ли файл» определяется по
/// `content_hash`, а из выдачи поле вырезалось как служебное. Расчёт снят —
/// колонка больше не нужна.
///
/// `DROP COLUMN` доступен начиная с SQLite 3.35. Если сборка старше или колонка
/// уже удалена, ошибка проглатывается: база остаётся рабочей, в ней просто
/// сохранится неиспользуемый столбец.
fn migrate_v6(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let has_column: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('files') WHERE name = 'ast_hash'")?
        .exists([])?;
    if has_column {
        let _ = conn.execute("ALTER TABLE files DROP COLUMN ast_hash", []);
    }
    Ok(())
}

/// Миграция v7: таблица `index_state` — служебные отметки о ходе индексации.
///
/// Пока отметка одна — «массовая загрузка не завершена». Она ставится перед
/// снятием индексов и снимается после того, как они пересозданы. Если процесс
/// убили посередине (нехватка памяти, перезагрузка машины), отметка остаётся в
/// базе, и следующий запуск понимает: записанные порции в базе есть, но
/// индексов и полнотекстового поиска на них нет — базу нельзя считать готовой,
/// нужно дочитать остаток файлов и достроить индексы.
fn migrate_v7(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS index_state (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )?;
    Ok(())
}

/// Миграция v8: таблица `file_parse_issues` — признак неполного разбора файла
/// кода (#138): парсер нашёл в тексте объявления, которых нет в результате.
/// Строка живёт, пока файл разбирается неполно: успешный повторный разбор её
/// снимает, удаление файла уносит каскадом. Базы прежних версий без таблицы
/// читаются как «признаков нет».
fn migrate_v8(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS file_parse_issues (
            file_id      INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
            reason       TEXT    NOT NULL,
            line         INTEGER,
            missing_json TEXT    NOT NULL DEFAULT '[]'
        );",
    )?;
    Ok(())
}

/// Миграция v9: таблица `file_marks` — признаки содержимого файла: байты не в
/// UTF-8 заменены (#211), шапка объявляет файл производным (#196). Строка есть
/// только у файла с признаком, удаление файла уносит её каскадом.
fn migrate_v9(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS file_marks (
            file_id        INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
            lossy          INTEGER NOT NULL DEFAULT 0,
            derived_line   INTEGER,
            derived_phrase TEXT
        );",
    )
}

/// С этой версии данных признаки в `file_marks` есть у всех файлов.
pub const FILE_MARKS_DATA_VERSION: u32 = 26;

/// Ключ отметки «массовая загрузка не завершена» в таблице `index_state`.
pub const BULK_IN_PROGRESS_KEY: &str = "bulk_load_in_progress";

/// Ключ отметки «слой надстройки дошёл до конца» в `index_state`.
///
/// Снимается на время полного пересбора надстройки расширением и выставляется
/// после его завершения. Отсутствие ключа читается как «завершён»: базы
/// прежних версий и репозитории без надстройки не должны считаться оборванными.
pub const EXTRAS_BUILD_COMPLETE_KEY: &str = "extras_build_complete";

/// Ключ отметки «файлы записаны, а надстройка по ним ещё не обновлена» (#159).
///
/// Ставится в той же транзакции, что и строки файлов, снимается после обновления
/// надстройки. Если процесс сняли между этими шагами, следующий запуск видит
/// файлы без изменений и без отметки пропустил бы надстройку.
pub const EXTRAS_STALE_KEY: &str = "extras_stale";

/// Ключ отметки «полнотекстовый поиск ещё не собран» в `index_state`.
///
/// Ставится массовой загрузкой, когда ядро намеренно отложило наполнение FTS
/// (`IndexConfig::defer_fts`) ради ранней готовности: остальные инструменты
/// отвечают, а `search_function`/`search_class`/`search_text` закрыты до конца
/// сборки. Снимается в [`crate::storage::Storage::build_fts_deferred`].
pub const FTS_BUILD_PENDING_KEY: &str = "fts_build_pending";

/// Осталась ли в базе отметка о незавершённой массовой загрузке.
///
/// Отсутствие таблицы (база от прежней версии) читается как «отметки нет»:
/// такие базы собирались одним куском и либо достроены, либо пусты.
pub fn bulk_load_in_progress(conn: &rusqlite::Connection) -> bool {
    conn.query_row(
        "SELECT 1 FROM index_state WHERE key = ?1",
        rusqlite::params![BULK_IN_PROGRESS_KEY],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
        == 1
}

/// Номер версии данных, которые собирает ТЕКУЩИЙ бинарник.
///
/// Это НЕ `CARGO_PKG_VERSION`: номер поднимается вручную и только тогда, когда
/// правка меняет СОСТАВ или РАЗБОР собираемых данных — новая таблица надстройки,
/// новый разбор, изменившийся смысл колонки. Правки слоя выдачи номер не трогают.
///
/// Значение 1 выбрано так, что все базы, собранные прежними версиями, читаются
/// как версия 0 и объявляются устаревшими. Это решение владельца, а не следствие
/// сравнения номеров.
///
/// 2 — состав графа вызовов и обращений изменился: у платформенных рёбер
/// (события форм, подписки, перехваты расширений) появился адрес цели, вызовы
/// глобальных функций платформы выделены в отдельный класс `platform`, а
/// обращения к макетам и общим картинкам записываются в `metadata_code_usages`
/// новыми видами. Схема таблиц при этом не менялась, поэтому база версии 1
/// читается, — но граф в ней собран по прежним правилам, и инструменты ответят
/// по ней «вызывающих нет» там, где привязка есть. Такую базу нужно один раз
/// пересобрать: `index --force`.
///
/// 4 — в `data_links` появился вид `metadata_property`: ссылки из свойств
/// метаданных (`<MainDataCompositionSchema>` отчёта → его макет). База версии 3
/// читается, но в ней этих рёбер нет, и макеты регламентированных отчётов
/// попадают в список неиспользуемых объектов — пересобрать: `index --force`.
/// 5 — подписки сохраняют наборы типов, состав определяемых типов и владельца
/// конфигурации; глубокие области выгрузки больше не отсекаются.
/// 6 — имена 1С, полученные из путей, записываются в NFC. Для восстановления
/// пропущенных структур и связей на выгрузках с NFD нужен полный пересбор.
/// 7 — изменился разбор модулей и состав графа: маркеры `#Вставка`/`#Удаление`
/// затираются до разбора (#42), соседние строковые литералы склеиваются, а
/// аннотации и директива перед методом собираются вместе (#45); английский
/// вариант языка распознаётся в графе вызовов, макетах и `posting_map` (#43, #44).
/// База версии 6 читается, но собрана по прежним правилам: методы с маркерами или
/// соседними литералами могли пропасть, переопределения и директивы — потеряться.
/// Пересобрать: `index --force`.
/// 8 — форма с именем `Form` больше не даёт фантомную форму `Form.xml`, а её
/// модуль находит владельца: в перечень модулей попадает модуль формы, события
/// форм, включая общие, связываются с обработчиками. Индекс прав ролей
/// дополнен настройками, явными запретами и признаком RLS. База версии 7
/// читается, для новых сведений требуется `index --force`.
/// 9 — граф вызовов адресует вызов общего модуля через переменную
/// (`Модуль = ОбщийМодуль("Имя"); Модуль.Метод()`): такие рёбра получают адрес и
/// остаются в графе, у процедуры появляются вызывающие. База версии 8 читается,
/// но этих рёбер в ней нет — пересобрать: `index --force`.
/// 10 — у вызовов методов результата выражения в BSL сохраняется вид
/// получателя, включая прямой вызов через фабрику общего модуля.
/// База версии 9 читается, для исправления графа BSL нужен `index --force`.
/// 11 — исправлены владельцы модулей и форм в обоих форматах выгрузки
/// и пересчёт прямых вызовов при изменении экспортов. Для исправления
/// существующих данных BSL нужен `index --force`.
/// 12 — граф BSL сохраняет приёмник и разрешает вызовы через фабрику
/// менеджера. Для уже построенного графа требуется `index --force`.
/// 13 — формы Конфигуратора объединяют обработчики основы и расширений,
/// сохраняя исходные описания; копии из блока `BaseForm` не индексируются.
/// 14 — соседние строковые литералы на разных строках сохраняют процедуры
/// модуля; граф BSL связывает вызовы общих модулей независимо от регистра модуля.
/// 15 — формы EDT объединяют обработчики одноимённых форм разных проектов
/// и адресуют каждый обработчик в модуле его формы. Для обновления — `index --force`.
/// 16 — подписка, заимствованная расширением, хранится в `event_subscriptions`
/// с признаком `adopted` вместо того, чтобы выпадать; повторённая директива
/// пишется в описание метода один раз; `ref_type` распознаёт менеджеры записи
/// и значения и типы табличных частей. База версии 15 читается, для новых
/// сведений требуется `index --force`.
/// 17 — `metadata_objects.synonyms_json` хранит подписи синонима объекта по
/// языкам (#123), `name_like` ищет и по ним. Вложенные подсистемы получают имя по
/// цепочке родителей (#120), формы и предопределённые значения из литералов —
/// свои виды обращений (#121), тип значения характеристик ПВХ — рёбра
/// `value_type` (#122). Колонка добавляется миграцией при открытии индексатором;
/// база версии 16 читается, поиск по переводам и новые сведения появятся после
/// `index --force`.
/// 18 — схемы компоновки сохраняют вложенные схемы (`<nestedSchema>`, #126):
/// наборы с принадлежностью схеме (`dcs_datasets.nested_schema`), их секции
/// (`dcs_schemas.nested_schemas_json`) и рёбра `dcs_query`; поля псевдонима
/// таблицы в тексте запроса СКД (`Документ.Дата` при `КАК Документ`) больше не
/// дают рёбер `dcs_query` (#127). Колонки добавляет миграция; база версии 17
/// читается, новые сведения появятся после `index --force`.
/// 19 — полное имя в строке вне текста запроса больше не считается `query`
/// (#129): формы через перенос аргумента и отдельной строкой —
/// `form_via_literal`, аргумент `Добавить` у блокировки данных —
/// `data_lock_via_literal`, прочее — `full_name_via_literal`. Проекты EDT
/// учитываются все, а не первый найденный: объекты, права, модули и СКД второго
/// проекта (#137). Неполный разбор файла больше не выглядит пустым или полным
/// результатом (#138): кодировка UTF-16 с BOM в XML выгрузки распознаётся, а
/// потерянные процедуры модуля, оборванный XML объекта и сломанные права роли
/// получают признак (`file_parse_issues`, `metadata_parse_issues`; таблицы
/// добавляет миграция). База версии 18 читается без признаков, новые сведения
/// появятся после `index --force`.
/// 20 — собственные объекты расширений без `ObjectBelonging` записаны за
/// расширением (#140), а порядок областей выгрузки не зависит от файловой
/// системы (#145). Закомментированная часть запроса не даёт обращений (#142),
/// `ОбщегоНазначения.ОбщийМодуль("Имя")` и менеджер во множественном числе дают
/// (#149). Добавлены реквизиты адресации задачи (#143) и схемы компоновки
/// Конфигуратора больше `max_file_size` (#144). База версии 19 читается, новые
/// сведения появятся после `index --force`.
/// 21 — вызов метода через переменную с общим модулем или модулем менеджера
/// получает адрес, если метод экспортирует ровно один из одноимённых модулей:
/// раньше код в расширении лишал адреса все вызовы модуля (#150). База версии 20
/// читается, недостающие рёбра появятся после `index --force`.
/// 22 — вызов по имени из модуля расширения ведёт в тот же модуль основы, а
/// `ПродолжитьВызов` — в исходный метод (#152). Реквизиты адресации задачи дают
/// связи данных (#153). База версии 21 читается, новые рёбра появятся после
/// `index --force`.
///
/// 23 — состав таблиц прежний. Точечные обновления прежних версий могли разойтись
/// с полным проходом (#158–#164), и по самой базе этого не видно: такие индексы
/// отмечаются устаревшими, чтобы их пересобрали.
///
/// 24 — имя объекта литералом в скобках (`Документы["Накладная"]`) даёт
/// обращение `manager`, как запись через точку (#167). База версии 23 читается,
/// новые обращения появятся после `index --force`.
///
/// 25 — первая строка комментария в начале модуля попадает в слова процедуры (#184),
/// верхние подсистемы ведёт только состав конфигурации, файл содержимого макета
/// выбирается по его виду (#176), обращения `ОбщийМодуль(` с переносом строки видны, а
/// навигационные ссылки не считаются запросом (#192). Точечные обновления прежних версий могли разойтись с
/// полным проходом. База версии 24 читается, исправит её `index --force`.
///
/// 26 — в графе вызовов появились пропущенные вызовы Go, JavaScript, TypeScript, C++,
/// Rust и Swift, у классов TypeScript и Java верны `bases`, а операции C++ записаны под
/// своими именами (#194). База версии 25 читается, новые сведения появятся после
/// `index --force`.
///
/// 27 — подпись табличной части выгрузки Конфигуратора записана в индекс, подписи
/// реквизитов и макетов EDT и описание объекта взяты на русском (#220). Генераторы
/// JavaScript и TypeScript и строки после `#define` с пробелом в конце разобраны, имя
/// операции C++ записано в одном виде (#221). База версии 26 читается, новые сведения
/// появятся после `index --force`.
///
/// 28 — граф вызовов 1С не различает регистр имён: обработчики форм и подписок, методы
/// модулей менеджеров, модулей объектов и функции платформы находятся в любом написании
/// (#234). Импорты Rust, PHP, JavaScript, TypeScript, Python и Go, которые терялись или
/// записывались одной строкой (#237), типы из `typedef` и `using` и вложенные записи C и
/// C++ (#238). База версии 27 читается, новые сведения появятся после `index --force`.
///
/// 29 — адрес вызова общего модуля через переменную берётся из присваивания, которое
/// доходит до вызова. У поля с более чем 30 ссылочными типами записаны все цели, а не
/// только `*Multiple`; в составе определяемых типов — объекты и наборы записей; типы
/// характеристик ведут в план видов характеристик, а тип заимствованного реквизита для
/// контроля ссылкой не считается. В структуре объектов есть команды журналов и типы,
/// добавленные расширением. Хранится содержимое файлов до 16 МБ. База версии 28
/// читается, новые сведения появятся после `index --force`.
///
/// 30 — связь схемы компоновки с таблицей (`dcs_query`) не пишется по
/// закомментированным строкам запроса. База версии 29 читается, лишние связи уйдут
/// после `index --force`.
pub const INDEX_DATA_VERSION: u32 = 30;

/// С какой версии данных полны права ролей и источники подписок на события. Следующие
/// версии их не меняли, и ответы по такому индексу не беднее; поднимать только вместе с
/// изменением этих данных.
pub const ROLES_AND_EVENTS_SINCE: u32 = 26;

/// Ключ номера версии данных в таблице `index_state`.
pub const DATA_VERSION_KEY: &str = "index_data_version";

/// Номер версии данных, которым собрана база.
///
/// Как и [`bulk_load_in_progress`]: отсутствие ключа, отсутствие таблицы (база от
/// прежней версии) и нечисловое значение читаются как `0` — «номер не проставлен».
pub fn index_data_version(conn: &rusqlite::Connection) -> u32 {
    conn.query_row(
        "SELECT value FROM index_state WHERE key = ?1",
        rusqlite::params![DATA_VERSION_KEY],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .and_then(|v| v.trim().parse::<u32>().ok())
    .unwrap_or(0)
}

/// Сколько ждать чужую запись, прежде чем признать, что в WAL базу не перевести.
/// Столько же ждут остальные запросы: это умолчание `busy_timeout` в rusqlite.
const WAL_SWITCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Включает WAL для параллельного чтения/записи.
///
/// Новую базу `serve` и демон открывают одновременно. Пока она не в WAL и в неё пишет
/// другой процесс, SQLite отвечает на этот PRAGMA «database is locked» сразу, не
/// выдерживая `busy_timeout`, поэтому ожидание здесь своё.
fn enable_wal(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let started = Instant::now();
    loop {
        match conn.execute_batch("PRAGMA journal_mode=WAL;") {
            Err(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && started.elapsed() < WAL_SWITCH_TIMEOUT =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            done => return done,
        }
    }
}

/// Инициализирует базу данных: применяет PRAGMA и создаёт схему
pub fn initialize(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    enable_wal(conn)?;
    // Снижаем нагрузку на диск — допускаем задержку fsync
    conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
    // Принудительно включаем поддержку внешних ключей
    conn.execute_batch("PRAGMA foreign_keys=ON;")?;
    // Кеш ~64 МБ (отрицательное значение — в кибибайтах)
    conn.execute_batch("PRAGMA cache_size=-64000;")?;
    // Memory-mapped I/O: 256 МБ — снижает количество read/write syscall на диске
    conn.execute_batch("PRAGMA mmap_size=268435456;")?;
    // Агрессивный auto-checkpoint WAL: каждые 500 страниц (~2 МБ). Без этого
    // при длинных транзакциях (update metadata на 93К файлов) WAL растёт до
    // многогигабайтных размеров и забивает диск.
    conn.execute_batch("PRAGMA wal_autocheckpoint=500;")?;
    // Предельный размер WAL — после checkpoint файл truncate'ится до 64 МБ
    conn.execute_batch("PRAGMA journal_size_limit=67108864;")?;
    create_objects(conn)
}

/// Создаёт в базе всё, чего в ней нет: таблицы, миграции, триггеры, индексы.
///
/// Нужна каждому открытию на запись, и файла, и снимка в память. Схема создаётся
/// не одной транзакцией, поэтому открыть можно и файл, который другой процесс
/// ещё не досоздал: в нём может не быть любой её части.
pub fn create_objects(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    // Применяем DDL-схему: таблицы и FTS-виртуальные таблицы
    conn.execute_batch(SQL_SCHEMA)?;
    apply_all_migrations(conn)?;
    // Прошлая массовая загрузка оборвалась: индексы и триггеры сейчас строить
    // незачем — ближайший проход всё равно снимет их, чтобы дочитать остаток
    // файлов, а на непустой базе их построение стоит минуты. Достроит их тот
    // же проход, когда дойдёт до конца.
    if bulk_load_in_progress(conn) {
        return Ok(());
    }
    // Создаём триггеры
    conn.execute_batch(TRIGGERS_SQL)?;
    // Создаём индексы
    conn.execute_batch(INDEXES_SQL)?;
    Ok(())
}

/// Инициализация для режима только чтения — без записи в БД.
/// Устанавливает только read-safe PRAGMA, не создаёт таблиц и индексов.
pub fn initialize_readonly(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch("PRAGMA foreign_keys=ON;")?;
    conn.execute_batch("PRAGMA cache_size=-64000;")?;
    conn.execute_batch("PRAGMA query_only=ON;")?;
    Ok(())
}

/// Миграция v2: добавить колонки override_type/override_target для BSL-расширений.
/// Безопасно вызывать повторно — проверяет наличие колонки перед ALTER.
pub fn migrate_v2(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let has_col = conn
        .prepare("SELECT override_type FROM functions LIMIT 0")
        .is_ok();
    if !has_col {
        conn.execute_batch(
            "ALTER TABLE functions ADD COLUMN override_type TEXT;
             ALTER TABLE functions ADD COLUMN override_target TEXT;",
        )?;
    }
    Ok(())
}

/// Миграция v3: добавить колонки mtime/file_size в таблицу files для mtime pre-filter.
/// Безопасно вызывать повторно — проверяет наличие колонки перед ALTER.
pub fn migrate_v3(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let has_col = conn.prepare("SELECT mtime FROM files LIMIT 0").is_ok();
    if !has_col {
        conn.execute_batch(
            "ALTER TABLE files ADD COLUMN mtime INTEGER;
             ALTER TABLE files ADD COLUMN file_size INTEGER;",
        )?;
    }
    Ok(())
}

/// Миграция v4 (Phase 2): таблица `file_contents` для хранения сжатого content
/// code-файлов (.py/.bsl/.rs/.ts и т.п.). Text-файлы продолжают жить в `text_files`.
///
/// Структура:
///   * `file_id`      — PK, FK на `files(id)` с каскадным удалением.
///   * `content_blob` — содержимое, сжатое zstd. NULL для oversize-файлов.
///   * `oversize`     — 0/1 флаг: файл превышает `max_code_file_size_bytes` и не сохранён.
///
/// Зачем oversize-флаг отдельно: позволяет отличить «backfill ещё не дошёл до этого
/// файла» (записи нет) от «файл больше лимита, content намеренно не сохранён»
/// (запись есть, oversize=1, blob=NULL).
pub fn migrate_v4(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS file_contents (
            file_id      INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
            content_blob BLOB,
            oversize     INTEGER NOT NULL DEFAULT 0
         );",
    )?;
    Ok(())
}

/// Миграция v5: text-контент → zstd (`text_contents`) + `fts_text_files` → contentless.
///
/// Было: `text_files(id, file_id, content TEXT)` (сырой текст) + `fts_text_files`
/// в режиме external-content (`content='text_files'`). Стало:
/// `text_contents(file_id PK, content_blob BLOB zstd, oversize)` (структурно —
/// копия `file_contents` для кода) + `fts_text_files` contentless (`content=''`),
/// наполняемый напрямую из Rust.
///
/// Почему отдельная миграция, а не «просто перезалить»: режим хранения у FTS5
/// фиксируется при создании и командой не меняется — указатель пересоздаём.
/// Перенос делается НА МЕСТЕ (читаем `text_files`, жмём в `text_contents`,
/// кормим новый указатель) — без полной переиндексации (разбор кода/XML не
/// трогается). Идемпотентно: если `text_contents` уже есть и `fts_text_files`
/// уже contentless — выходим сразу.
pub fn migrate_v5(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    // Сигнал завершения миграции — ОТСУТСТВИЕ таблицы text_files. Это надёжно
    // при обрыве: если перенос оборвался посреди цикла, text_files ещё на месте
    // → на следующем старте перемигрируем ПОЛНОСТЬЮ заново (идемпотентно).
    let has_old_text_files = conn.prepare("SELECT 1 FROM text_files LIMIT 0").is_ok();
    if !has_old_text_files {
        // text_files нет → миграция завершена ЛИБО это свежая БД. В обоих
        // случаях лишь гарантируем существование text_contents (на свежей БД
        // SQL_SCHEMA её не создаёт — это делает миграция; fts_text_files там
        // уже contentless из SQL_SCHEMA).
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS text_contents (
                file_id      INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
                content_blob BLOB,
                oversize     INTEGER NOT NULL DEFAULT 0
             );",
        )?;
        return Ok(());
    }

    // text_files на месте → (пере)мигрируем ПОЛНОСТЬЮ. Идемпотентно даже после
    // обрыва: text_contents наполняется через INSERT OR REPLACE, указатель
    // пересоздаётся с нуля каждый прогон (нет дублей), text_files дропается
    // последним шагом.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS text_contents (
            file_id      INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
            content_blob BLOB,
            oversize     INTEGER NOT NULL DEFAULT 0
         );",
    )?;
    // Снимаем старые триггеры и пересоздаём указатель как contentless (с нуля).
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS fts_text_files_insert;
         DROP TRIGGER IF EXISTS fts_text_files_delete;
         DROP TRIGGER IF EXISTS fts_text_files_update;
         DROP TABLE IF EXISTS fts_text_files;
         CREATE VIRTUAL TABLE fts_text_files USING fts5(content, content='');",
    )?;
    // Перенос: старый сырой текст → zstd в text_contents + наполняем указатель.
    const ZSTD_LEVEL: i32 = 3; // как у file_contents
    let rows: Vec<(i64, String)> = {
        let mut sel = conn.prepare("SELECT file_id, content FROM text_files")?;
        let mapped = sel
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        mapped
    };
    {
        let mut ins_tc = conn.prepare(
            "INSERT OR REPLACE INTO text_contents (file_id, content_blob, oversize) \
             VALUES (?1, ?2, 0)",
        )?;
        let mut ins_fts =
            conn.prepare("INSERT INTO fts_text_files(rowid, content) VALUES (?1, ?2)")?;
        for (file_id, content) in rows {
            let blob = zstd::bulk::compress(content.as_bytes(), ZSTD_LEVEL)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            ins_tc.execute(rusqlite::params![file_id, blob])?;
            ins_fts.execute(rusqlite::params![file_id, content])?;
        }
    }
    conn.execute_batch("DROP TABLE text_files;")?;

    Ok(())
}

/// Удалить обычные B-tree индексы (перед bulk-load), НЕ трогая FTS-триггеры.
///
/// Вызывается перед массовой загрузкой данных, чтобы ускорить INSERT:
/// без индексов вставка работает значительно быстрее.
pub fn drop_indexes(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        -- Удаляем индексы на таблице files
        DROP INDEX IF EXISTS idx_files_path;
        DROP INDEX IF EXISTS idx_files_hash;

        -- Удаляем индексы на таблице functions
        DROP INDEX IF EXISTS idx_functions_name;
        DROP INDEX IF EXISTS idx_functions_name_nfc;
        DROP INDEX IF EXISTS idx_functions_qname;
        DROP INDEX IF EXISTS idx_functions_file;

        -- Удаляем индексы на таблице classes
        DROP INDEX IF EXISTS idx_classes_name;
        DROP INDEX IF EXISTS idx_classes_file;

        -- Удаляем индексы на таблице imports
        DROP INDEX IF EXISTS idx_imports_module;
        DROP INDEX IF EXISTS idx_imports_name;
        DROP INDEX IF EXISTS idx_imports_file;

        -- Удаляем индексы на таблице calls
        DROP INDEX IF EXISTS idx_calls_caller;
        DROP INDEX IF EXISTS idx_calls_callee;
        DROP INDEX IF EXISTS idx_calls_file;

        -- Удаляем индексы на таблице variables
        DROP INDEX IF EXISTS idx_variables_name;
        DROP INDEX IF EXISTS idx_variables_file;
    ",
    )?;
    Ok(())
}

/// Удалить FTS-триггеры (functions/classes), НЕ трогая B-tree индексы.
///
/// Нужно ДО пакетного DELETE старых строк при bulk-обновлении непустой БД:
/// иначе каждый удаляемый ряд построчно дёргает fts_*_delete-триггер (скрытый
/// тормоз). FTS всё равно перестраивается целиком в rebuild_indexes_and_triggers().
/// text_files-триггеров с migrate_v5 нет (указатель fts_text_files стал
/// contentless и наполняется из Rust), но DROP IF EXISTS оставлен для БД,
/// не прошедших миграцию.
pub fn drop_fts_triggers(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        -- Удаляем FTS-триггеры functions
        DROP TRIGGER IF EXISTS fts_functions_insert;
        DROP TRIGGER IF EXISTS fts_functions_delete;
        DROP TRIGGER IF EXISTS fts_functions_update;

        -- Удаляем FTS-триггеры classes
        DROP TRIGGER IF EXISTS fts_classes_insert;
        DROP TRIGGER IF EXISTS fts_classes_delete;
        DROP TRIGGER IF EXISTS fts_classes_update;

        -- Удаляем FTS-триггеры text_files (совместимость с домиграционными БД)
        DROP TRIGGER IF EXISTS fts_text_files_insert;
        DROP TRIGGER IF EXISTS fts_text_files_delete;
        DROP TRIGGER IF EXISTS fts_text_files_update;
    ",
    )?;
    Ok(())
}

/// Удалить все обычные индексы и FTS-триггеры (перед bulk-load).
///
/// Композиция [`drop_indexes`] + [`drop_fts_triggers`]. Сохранена как единая
/// точка вызова для первичной bulk-индексации (свежая БД).
pub fn drop_indexes_and_triggers(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    drop_indexes(conn)?;
    drop_fts_triggers(conn)?;
    Ok(())
}

/// Пересоздать индексы и FTS-триггеры, затем (если `skip_fts = false`)
/// перестроить FTS-индексы (после bulk-load).
///
/// Последовательность:
/// 1. Пересоздаём обычные индексы (один проход по данным — дешевле инкрементальных обновлений).
/// 2. Пересоздаём FTS-триггеры для будущих изменений.
/// 3. Rebuild FTS-индексов из уже загруженных данных (команда 'rebuild').
///
/// `skip_fts = true` — отложенная сборка полнотекста (`defer_fts`): триггеры
/// создаются (инкремент после сборки работает), а FTS оставляется пустым/старым
/// до [`crate::storage::Storage::build_fts_deferred`]. Поиск в это время закрыт
/// флагом `fts_build_pending`.
pub fn rebuild_indexes_and_triggers(
    conn: &rusqlite::Connection,
    skip_fts: bool,
) -> rusqlite::Result<()> {
    // Массовая фаза: построение всех индексов и перестройка полнотекста. Кеш
    // страниц на время фазы поднимаем (на больших базах 64 МБ мало: дерево
    // индексов и FTS не помещается, работа уходит в случайные чтения), после —
    // возвращаем прежний, чтобы не занимать память у демона.
    let prev_cache: i64 = conn.query_row("PRAGMA cache_size", [], |r| r.get(0))?;
    conn.execute_batch("PRAGMA cache_size=-262144;")?;

    let t = std::time::Instant::now();
    // Создаём индексы
    conn.execute_batch(INDEXES_SQL)?;
    tracing::debug!(
        "массовая загрузка: индексы созданы за {} мс",
        t.elapsed().as_millis()
    );

    // Создаём FTS-триггеры
    conn.execute_batch(TRIGGERS_SQL)?;

    if !skip_fts {
        // Перестраиваем FTS-индексы из данных основных таблиц (команда 'rebuild').
        // fts_text_files не перестраивается через 'rebuild' — он contentless, таблицы-
        // источника для rebuild у него нет. Для него слова подаёт Rust-код через
        // text_contents (в т.ч. на bulk-load), поэтому в этой функции он уже наполнен.
        let t = std::time::Instant::now();
        conn.execute_batch("INSERT INTO fts_functions(fts_functions) VALUES('rebuild');")?;
        tracing::debug!(
            "массовая загрузка: полнотекст функций перестроен за {} мс",
            t.elapsed().as_millis()
        );
        let t = std::time::Instant::now();
        conn.execute_batch("INSERT INTO fts_classes(fts_classes) VALUES('rebuild');")?;
        tracing::debug!(
            "массовая загрузка: полнотекст классов перестроен за {} мс",
            t.elapsed().as_millis()
        );
    }

    conn.execute_batch(&format!("PRAGMA cache_size={};", prev_cache))?;
    Ok(())
}
