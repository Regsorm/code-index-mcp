// SQLite-схема, специфичная для конфигураций 1С.
//
// Таблицы здесь дополняют базовую схему `code_index_core::storage::schema`.
// Они не реплицируют generic-классы (для них есть `classes` в core),
// а добавляют именно метаданные 1С: типы объектов, реквизиты, формы и
// их обработчики, подписки на события.
//
// На этапе 3 здесь только DDL — заполнение приходит на этапе 4 одновременно
// с графом вызовов. Сами таблицы создаются через
// `LanguageProcessor::schema_extensions()` при первом открытии БД
// репозитория с `language = "bsl"`.

/// DDL подписок, общий для новой базы и миграции ключа владельца.
pub const EVENT_SUBSCRIPTIONS_DDL: &str = "
    CREATE TABLE IF NOT EXISTS event_subscriptions (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        name TEXT NOT NULL,
        event TEXT NOT NULL,
        handler_module TEXT NOT NULL,
        handler_proc TEXT NOT NULL,
        sources_json TEXT,
        owner TEXT NOT NULL DEFAULT '',
        source_path TEXT NOT NULL DEFAULT '',
        type_sets_json TEXT NOT NULL DEFAULT '[]',
        warnings_json TEXT NOT NULL DEFAULT '[]',
        -- 1 — подписка основной конфигурации, заимствованная расширением
        -- (ObjectBelonging=Adopted): строка несёт добавленные расширением
        -- источники, событие и обработчик пусты — их задаёт основная конфигурация.
        adopted INTEGER NOT NULL DEFAULT 0,
        UNIQUE(repo, owner, name)
    );";

/// DDL модулей, общий для новой базы и миграции ключа расширения.
pub const METADATA_MODULES_DDL: &str = "
    CREATE TABLE IF NOT EXISTS metadata_modules (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        full_name TEXT NOT NULL,
        object_name TEXT NOT NULL,
        module_type TEXT NOT NULL,
        object_id TEXT NOT NULL,
        property_id TEXT NOT NULL,
        config_version TEXT,
        code_path TEXT,
        extension_name TEXT,
        UNIQUE(repo, full_name, extension_name)
    );
    ";

/// Индексы `metadata_modules` — тоже переиспользуются миграцией.
pub const METADATA_MODULES_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS idx_mm_repo ON metadata_modules(repo);",
    "CREATE INDEX IF NOT EXISTS idx_mm_object_name ON metadata_modules(repo, object_name);",
    "CREATE INDEX IF NOT EXISTS idx_mm_module_type ON metadata_modules(repo, module_type);",
    "CREATE INDEX IF NOT EXISTS idx_mm_object_id ON metadata_modules(object_id);",
    "CREATE INDEX IF NOT EXISTS idx_mm_extension ON metadata_modules(repo, extension_name);",
    // Модуль по пути: перехваты расширениями и пофайловое удаление строки (E-5).
    "CREATE INDEX IF NOT EXISTS idx_mm_code_path ON metadata_modules(repo, code_path);",
];

/// DDL трёх FTS-триггеров `procedure_enrichment` (INSERT/DELETE/UPDATE) —
/// отдельной константой, потому что переиспользуется и в SCHEMA_EXTENSIONS,
/// и в bulk-пересборке термов (`build_procedure_terms_from_staging`), где
/// триггеры снимаются на время массовой вставки и ставятся обратно.
pub const PE_FTS_TRIGGERS_DDL: &str = "
    CREATE TRIGGER IF NOT EXISTS pe_fts_insert
    AFTER INSERT ON procedure_enrichment BEGIN
        INSERT INTO fts_procedure_enrichment(rowid, terms)
        VALUES (new.id, new.terms);
    END;
    CREATE TRIGGER IF NOT EXISTS pe_fts_delete
    AFTER DELETE ON procedure_enrichment BEGIN
        INSERT INTO fts_procedure_enrichment(fts_procedure_enrichment, rowid, terms)
        VALUES ('delete', old.id, old.terms);
    END;
    CREATE TRIGGER IF NOT EXISTS pe_fts_update
    AFTER UPDATE ON procedure_enrichment BEGIN
        INSERT INTO fts_procedure_enrichment(fts_procedure_enrichment, rowid, terms)
        VALUES ('delete', old.id, old.terms);
        INSERT INTO fts_procedure_enrichment(rowid, terms)
        VALUES (new.id, new.terms);
    END;
    ";

/// CREATE TABLE / INDEX для специфичных 1С-таблиц.
/// Идемпотентно — все CREATE через IF NOT EXISTS.
pub const SCHEMA_EXTENSIONS: &[&str] = &[
    // ── metadata_objects ──────────────────────────────────────────────────
    // Один объект конфигурации 1С: справочник, документ, регистр и т.д.
    // `meta_type` — категория (Catalog / Document / InformationRegister / ...);
    // `attributes_json` — реквизиты, табличные части, ресурсы, измерения,
    // команды объекта (commands, W4) и пр. секции в виде структурированного
    // JSON (форма извлекается xml::configuration).
    //
    // `(repo, full_name)` уникален в пределах одного репо: full_name —
    // канонический идентификатор вида `Catalog.Контрагенты`.
    "
    CREATE TABLE IF NOT EXISTS metadata_objects (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        full_name TEXT NOT NULL,
        meta_type TEXT NOT NULL,
        name TEXT NOT NULL,
        synonym TEXT,
        attributes_json TEXT,
        -- Подписи синонима по языкам: JSON-объект «код языка → текст» (#123).
        -- NULL — подписей нет либо индекс собран версией без этой колонки.
        -- Основной synonym не меняется: он по-прежнему ru-представление.
        synonyms_json TEXT,
        -- Владелец объекта в multi-config выгрузке: '' — базовая конфигурация
        -- (или объект расширения с ObjectBelonging=Adopted, т.е. заимствованный
        -- из базовой); 'Extensions/<EF_X>' — собственный (Native) объект
        -- расширения. Нужен для diff-удаления перечня по владельцу, когда
        -- Configuration.xml перестаёт быть триггером полного пересбора.
        sub_config TEXT NOT NULL DEFAULT '',
        -- full_name_key = lower(full_name): регистронезависимый резолв имени на
        -- входе объектных инструментов (SQLite lower() кириллицу не берёт —
        -- считаем в Rust, как у to_object_key). Без него запрос с иным
        -- регистром отвечал молчаливым нулём вместо данных объекта.
        full_name_key TEXT NOT NULL DEFAULT '',
        UNIQUE(repo, full_name)
    );
    ",
    "CREATE INDEX IF NOT EXISTS idx_metadata_objects_repo ON metadata_objects(repo);",
    "CREATE INDEX IF NOT EXISTS idx_metadata_objects_meta_type ON metadata_objects(repo, meta_type);",
    "CREATE INDEX IF NOT EXISTS idx_metadata_objects_name ON metadata_objects(name);",
    // idx_mo_full_key — резолв имени объекта без учёта регистра (одним seek).
    "CREATE INDEX IF NOT EXISTS idx_mo_full_key ON metadata_objects(repo, full_name_key);",

    // ── config_manifest ───────────────────────────────────────────────────
    // Плоский реестр строк ConfigDumpInfo.xml всех областей выгрузки (base +
    // каждое расширение). Одна строка = один элемент описи одной области:
    // объект (`Catalog.Контрагенты`, с configVersion), модуль
    // (`CommonModule.X.Module`, с configVersion) или структурный под-элемент
    // (`...Attribute.Основной` / `...TabularSection.Товары` / `...EnumValue.X`,
    // у которых своего configVersion в описи НЕТ → пустая строка).
    //
    // `area` — та же кодировка, что `metadata_objects.sub_config`: '' —
    // базовая конфигурация; 'extensions/<имя>' — область расширения. Один
    // заимствованный объект попадает сюда дважды: строкой area='' (дом-база)
    // и строкой area='extensions/<имя>' (заимствователь). Это НЕ дубль —
    // каждая строка отдельный факт «в такой-то области объект числится».
    //
    // Наполняется при полной индексации (`index_config_manifest`); источник
    // истины для diff-сверки Фазы 2 без опоры на порядок watcher-событий.
    "
    CREATE TABLE IF NOT EXISTS config_manifest (
        repo TEXT NOT NULL,
        area TEXT NOT NULL,
        full_name TEXT NOT NULL,
        config_version TEXT NOT NULL DEFAULT '',
        PRIMARY KEY (repo, area, full_name)
    ) WITHOUT ROWID;
    ",
    "CREATE INDEX IF NOT EXISTS idx_config_manifest_full_name ON config_manifest(repo, full_name);",

    // ── metadata_forms ────────────────────────────────────────────────────
    // Управляемая форма объекта конфигурации. `owner_full_name` —
    // владелец формы (например, `Document.РеализацияТоваровУслуг`),
    // `form_name` — её имя (`ФормаДокумента`).
    //
    // `handlers_json` — список обработчиков событий формы:
    // [{event: "ПриОткрытии", handler: "ПриОткрытии"}, ...]
    // (имя метода не всегда совпадает с именем события — БСП-расширения
    // часто нацеливаются на свои handlers).
    "
    CREATE TABLE IF NOT EXISTS metadata_forms (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        owner_full_name TEXT NOT NULL,
        form_name TEXT NOT NULL,
        handlers_json TEXT,
        source_paths_json TEXT NOT NULL DEFAULT '[]',
        parse_errors_json TEXT,
        UNIQUE(repo, owner_full_name, form_name)
    );
    ",
    "CREATE INDEX IF NOT EXISTS idx_metadata_forms_repo ON metadata_forms(repo);",
    "CREATE INDEX IF NOT EXISTS idx_metadata_forms_owner ON metadata_forms(repo, owner_full_name);",

    // ── event_subscriptions ───────────────────────────────────────────────
    // Подписка на события — связь «событие → процедура общего модуля».
    // Используется при построении графа вызовов: edge типа `subscription`
    // соединяет триггер платформы с реальным обработчиком.
    EVENT_SUBSCRIPTIONS_DDL,
    "CREATE INDEX IF NOT EXISTS idx_event_subscriptions_repo ON event_subscriptions(repo);",
    "CREATE INDEX IF NOT EXISTS idx_event_subscriptions_handler ON event_subscriptions(repo, handler_module, handler_proc);",
    "CREATE INDEX IF NOT EXISTS idx_event_subscriptions_path ON event_subscriptions(repo, source_path);",
    "CREATE TABLE IF NOT EXISTS subscription_defined_types (
        repo TEXT NOT NULL,
        owner TEXT NOT NULL,
        name TEXT NOT NULL,
        types_json TEXT NOT NULL,
        PRIMARY KEY(repo, owner, name)
    );",

    // ── proc_call_graph ───────────────────────────────────────────────────
    // Граф вызовов процедур/функций. Ребро — `(caller_proc_key, callee_*) +
    // тип ребра`.
    //
    // Типы рёбер (`call_type`):
    //   * `direct` — прямой вызов из BSL-кода (через AST core-парсера).
    //   * `subscription` — триггер платформы (запись документа) → handler
    //     общего модуля. Источник — таблица `event_subscriptions`.
    //   * `form_event` — событие формы (ПриОткрытии и т.п.) → процедура
    //     модуля формы. Источник — таблица `metadata_forms`.
    //   * `extension_override` — перехват в расширении (CFE). На этапе 4d
    //     не заполняется — нужен парсер расширения.
    //   * `external_assignment` — динамическое назначение через `Имя.Метод()`
    //     где `Имя` — переменная неопределённого типа. На этапе 4d не
    //     заполняется — требует runtime-анализа.
    //
    // `caller_proc_key` — стабильный идентификатор процедуры-вызывателя в
    // формате `<rel_path>::<procedure>` (тот же, что у
    // `procedure_enrichment.proc_key`; для direct строится JOIN'ом
    // calls ⋈ files). Это разводит одноимённые процедуры из разных модулей.
    // `callee_proc_key` — адрес цели в том же формате `<rel_path>::<name>`,
    // заполняет резолвер этапа 4e (локальный вызов / уникальный экспорт);
    // NULL когда статически не выводится однозначно (неоднозначный экспорт,
    // динамика, платформа). `callee_proc_name` — сырое имя как видно в
    // источнике (recall по имени, основа UNIQUE-дедупа, отображение).
    // subscription/form_event используют синтетические ключи (`event::…`,
    // `form::…`); extension_override — голые имена (резолв — этап 4f).
    //
    // UNIQUE-ключ предотвращает дубликаты — повторное `index_extras`
    // не плодит лишних записей.
    "
    CREATE TABLE IF NOT EXISTS proc_call_graph (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        caller_proc_key TEXT NOT NULL,
        callee_proc_name TEXT NOT NULL,
        callee_proc_key TEXT,
        call_type TEXT NOT NULL,
        UNIQUE(repo, caller_proc_key, callee_proc_name, call_type)
    );
    ",
    // Отдельные индексы по `repo` и по `callee_proc_name` не заводим:
    // первый — префикс idx_pcg_caller, второй обслуживал только произвольные
    // запросы bsl_sql (именованные инструменты ищут по caller/callee_key;
    // реверс «кто вызывает» закрывает core-таблица calls). Лишние деревья на
    // миллионе рёбер стоят секунды на каждом пересборе.
    "CREATE INDEX IF NOT EXISTS idx_pcg_caller ON proc_call_graph(repo, caller_proc_key);",
    // Тип ребра нужен только НЕ-direct слоям: их срезают и пересобирают по
    // `call_type` (subscription/form_event/extension_override). Сами direct-рёбра
    // (миллионы) в этот индекс не попадают — он в разы меньше и строится за
    // миллисекунды; запросы по direct идут через idx_pcg_caller/callee.
    "CREATE INDEX IF NOT EXISTS idx_pcg_call_type_nd ON proc_call_graph(repo, call_type) WHERE call_type <> 'direct';",
    // Индекс по адресу цели — частичный: рёбер с пустым адресом в типовой
    // торговой конфигурации ~112 тыс. при статистике «5 строк на значение», и
    // полный индекс планировщик брал для условия `callee_proc_key IS NULL`
    // точечного обновления — 108–144 мс на запрос вместо 0,1 мс.
    "CREATE INDEX IF NOT EXISTS idx_pcg_callee_key ON proc_call_graph(repo, callee_proc_key) WHERE callee_proc_key IS NOT NULL;",

    // ── metadata_modules ──────────────────────────────────────────────────
    // Модули BSL (`Module.bsl`, `ManagerModule.bsl`, `ObjectModule.bsl`,
    // `Forms/.../Module.bsl` и т.д.), привязанные к стабильным
    // отладочным идентификаторам платформы 1С:
    //
    //   * `object_id`     — UUID объекта-владельца / формы
    //                       (атрибут `uuid` корневого элемента в XML
    //                       объекта или формы).
    //   * `property_id`   — UUID типа модуля (известная константа платформы,
    //                       одна из 11 — см. `module_constants::MODULE_TYPE_PROPERTY_ID`).
    //                       Для отладки не достаточно одного `object_id` —
    //                       платформа разделяет «модуль объекта» и
    //                       «модуль менеджера» одного и того же документа.
    //   * `config_version`— хеш версии из `ConfigDumpInfo.xml`. Меняется
    //                       при каждом изменении конфигурации; пара
    //                       `(object_id, config_version)` однозначно
    //                       идентифицирует модуль для протокола dbgs.
    //
    // Тройка `(object_id, property_id, config_version)` — точное
    // соответствие тому что отправляет в `setBreakpoint` наш сервис
    // `dbgs-debug` (и платформенный отладчик 1С в целом). Эта таблица
    // позволяет агентам ставить breakpoint'ы по человекочитаемому
    // имени модуля без обращения к live-ИБ.
    //
    // `code_path` — путь к `.bsl`-файлу относительно корня репо;
    // совпадает с `files.path` core-индекса, что упрощает джойны.
    // `extension_name` — имя расширения для CFE (например
    // `extensions/EF_00_00805744_2`); пустая строка для base.
    //
    // `(repo, full_name)` уникален; `full_name` имеет вид
    // `<MetaType>.<Name>.<ModuleType>`, например
    // `Document.РеализацияТоваровУслуг.ManagerModule`.
    METADATA_MODULES_DDL,
    METADATA_MODULES_INDEXES[0],
    METADATA_MODULES_INDEXES[1],
    METADATA_MODULES_INDEXES[2],
    METADATA_MODULES_INDEXES[3],
    METADATA_MODULES_INDEXES[4],
    METADATA_MODULES_INDEXES[5],

    // ── exported_procs ────────────────────────────────────────────────────
    // Справочник экспортных процедур конфигурации: где какое имя объявлено
    // экспортным.
    //
    // Зачем нужен. Чтобы понять, куда ведёт вызов из изменившегося модуля,
    // мало самого модуля: в коде 1С вызов записан как `Модуль.Метод` или
    // просто `Метод`, и адрес выводится только знанием всей конфигурации —
    // в каком модуле это имя экспортно и не объявлено ли оно где-то ещё.
    // Раньше такой справочник собирался заново на КАЖДЫЙ пакет изменений,
    // полным перебором всех процедур с текстовым условием `args LIKE
    // '%) Экспорт%'` (экспортность нигде не хранилась). На типовой торговой
    // конфигурации это 9,4 секунды на пакет — независимо от того, изменился
    // один файл или тысяча.
    //
    // Теперь справочник постоянный: наполняется целиком при первичной
    // индексации и ведётся пофайлово (изменился модуль — переписаны строки
    // только этого пути).
    //
    // `kind` — вид модуля, от него зависит способ адресации вызова:
    //   * `common`  — общий модуль, вызов вида `ОбщегоНазначения.Метод`;
    //     `owner` = имя общего модуля;
    //   * `manager` — модуль менеджера, вызов `Справочники.Контрагенты.Метод`;
    //     `owner` = имя объекта, `folder` = папка типа (`Catalogs`);
    //   * `other`   — прочие модули; участвуют только в проверке
    //     «это имя где-нибудь экспортно».
    "
    CREATE TABLE IF NOT EXISTS exported_procs (
        repo TEXT NOT NULL,
        path TEXT NOT NULL,
        name TEXT NOT NULL,
        kind TEXT NOT NULL,
        owner TEXT,
        folder TEXT,
        PRIMARY KEY (repo, path, name)
    );
    ",
    "CREATE INDEX IF NOT EXISTS idx_ep_name ON exported_procs(repo, name);",
    "CREATE INDEX IF NOT EXISTS idx_ep_owner ON exported_procs(repo, kind, owner, name);",
    "CREATE INDEX IF NOT EXISTS idx_ep_folder ON exported_procs(repo, kind, folder, owner, name);",
    "CREATE INDEX IF NOT EXISTS idx_ep_path ON exported_procs(repo, path);",

    // ── procedure_enrichment ──────────────────────────────────────────────
    // LLM-обогащение процедур бизнес-терминами (этап 5a).
    //
    // Хранится отдельной таблицей, а НЕ колонкой в core::functions.
    // Причины:
    //   * core не должен знать про enrichment — это фича `bsl-extension`;
    //   * LLM-вывод стабилен между перепарсингами (не привязан к node_hash
    //     функции), но привязан к стабильному `proc_key` (= module.proc),
    //     который используется и в `proc_call_graph`;
    //   * включение/выключение enrichment не требует ALTER core-таблицы.
    //
    // `proc_key` — стабильный ключ процедуры в пределах репо
    // (`<module_name>.<procedure_name>`, тот же формат, что
    // `caller_proc_key` в `proc_call_graph`).
    //
    // `terms` — список бизнес-терминов через запятую, как вернула LLM.
    // Это и есть основной канал для FTS-поиска через `search_terms`.
    //
    // `signature` — отпечаток конфигурации, которой обогащали именно эту
    // запись. При смене модели в `[enrichment]` старые записи остаются,
    // но новые строки получают новую подпись; команда `enrich --reenrich`
    // обновляет всё под текущую подпись.
    //
    // `updated_at` — Unix epoch в секундах. Заполняется явно из Rust
    // (а не DEFAULT через strftime), потому что у нас разный приоритет
    // — bulk-import ставит время батча, а не каждой строки.
    "
    CREATE TABLE IF NOT EXISTS procedure_enrichment (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        proc_key TEXT NOT NULL,
        terms TEXT,
        signature TEXT,
        updated_at INTEGER NOT NULL DEFAULT 0,
        UNIQUE(repo, proc_key)
    );
    ",
    "CREATE INDEX IF NOT EXISTS idx_pe_repo ON procedure_enrichment(repo);",
    "CREATE INDEX IF NOT EXISTS idx_pe_proc_key ON procedure_enrichment(repo, proc_key);",

    // FTS5 виртуальная таблица для полнотекстового поиска по terms.
    // content='procedure_enrichment' + content_rowid='id' — стандартный
    // паттерн «external content» (как в core::fts_functions). Сама
    // виртуальная таблица не дублирует данные: хранит только
    // FTS-индекс, исходник в `procedure_enrichment`. Триггеры ниже
    // синхронизируют изменения автоматически.
    //
    // tokenize='trigram' (с 0.30.0; раньше unicode61) — substring-поиск и
    // словоформы без стемминга: запрос 'уточн' находит «УточнитьДанные»,
    // «Штрихкоду» матчится по подстроке «штрихкод». Кириллица фолдится
    // регистронезависимо (проверено на SQLite 3.45). Ограничение триграмм:
    // запрос короче 3 символов не матчится. Цена — FTS-индекс ~3× толще
    // unicode61, на термах (не полнотекст) это десятки МБ на конфигурацию.
    // Миграция существующих БД — `ensure_trigram_tokenizer` (drop+rebuild).
    "
    CREATE VIRTUAL TABLE IF NOT EXISTS fts_procedure_enrichment USING fts5(
        terms,
        content='procedure_enrichment',
        content_rowid='id',
        tokenize='trigram'
    );
    ",

    // Триггеры синхронизации FTS при INSERT/DELETE/UPDATE — единым DDL
    // PE_FTS_TRIGGERS_DDL (переиспользуется bulk-пересборкой термов, где
    // триггеры снимаются на время массовой вставки и ставятся обратно).
    PE_FTS_TRIGGERS_DDL,

    // ── embedding_meta ────────────────────────────────────────────────────
    // Глобальная (не per-repo) служебная таблица «ключ-значение» для
    // отпечатков моделей enrichment / embeddings. Хранит:
    //   * `enrichment_signature` = `<provider>:<model>` (этап 5a);
    //   * `embedding_signature`  = `<provider>:<model>:<dim>` (этап 5b).
    //
    // При первом запуске enrichment подпись пишется. На последующих —
    // сравнивается с конфигом; рассинхрон → warning + рекомендация
    // `bsl-indexer enrich --reenrich`. Подробнее — в `enrichment::signature`.
    "
    CREATE TABLE IF NOT EXISTS embedding_meta (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL,
        updated_at INTEGER NOT NULL DEFAULT (CAST(strftime('%s','now') AS INTEGER))
    );
    ",

    // ── data_links ────────────────────────────────────────────────────────
    // Граф связей ДАННЫХ конфигурации 1С: ребро «объект → объект» по
    // ссылочному типу реквизита/измерения. Дополняет `proc_call_graph`
    // (граф вызовов кода) — это про структуру данных, а не про поток
    // управления. Источник — XML отдельных объектов (Catalogs/<X>.xml,
    // Documents/<Y>.xml и т.д.), которые парсит `xml::object_attributes`.
    //
    // Ребро: `from_object` --[from_path]--> `to_object`.
    //   * `from_object` — владелец, канонический `<MetaType>.<Name>`
    //     (например `Document.РеализацияТоваровУслуг`).
    //   * `from_path`   — путь к реквизиту: имя реквизита шапки
    //     (`Контрагент`) либо `<ТабЧасть>.<Реквизит>` (`Товары.Номенклатура`),
    //     для измерения регистра — имя измерения, для свойства-ссылки —
    //     каноническое имя свойства (`MainDataCompositionSchema`).
    //   * `to_object`   — цель. Для конкретного типа — `<MetaType>.<Name>`
    //     (`Catalog.Контрагенты`). Для обобщённого («вся категория») —
    //     служебный *-узел: `*CatalogRef` / `*DocumentRef` / `*AnyRef`.
    //
    // `link_kind`:
    //   * `attr`          — ссылочный реквизит шапки.
    //   * `tabular_attr`  — ссылочный реквизит табличной части.
    //   * `register_dim`  — измерение регистра.
    //   * `addressing_attr` — реквизит адресации задачи (#153).
    //   * `recorder`      — движение: документ → регистр (этап 2).
    //   * `value_type`    — тип значения характеристик ПВХ: ссылочные типы
    //     корневого `<Type>`, `from_path` = `Type` (#122). Больше 30 целей
    //     свёртываются в `*Multiple`, как у реквизитов.
    //   * `owner`         — подчинённый справочник → владелец (W6, 0.32):
    //     `from_object` = подчинённый, `to_object` = владелец, from_path пуст.
    //   * `metadata_property` — ссылка из СВОЙСТВА метаданных (C2):
    //     основная схема компоновки данных отчёта
    //     (`<MainDataCompositionSchema>Report.X.Template.Y</...>` в формате
    //     Конфигуратора, `<mainDataCompositionSchema>` в EDT) → его макет.
    //     `from_object` = владелец свойства (`Report.X`), `from_path` =
    //     каноническое имя свойства (`MainDataCompositionSchema`), `to_object` =
    //     цель ссылки из XML. Из кода такой макет не берут — его открывает
    //     платформа по свойству, — и без ребра он попадал в список
    //     неиспользуемых объектов.
    //   ── связи конфигурационного уровня (xml::metadata_refs, этап 3.1) ──
    //   * `subsystem_content`          — подсистема → объект её состава.
    //     `from_object` = `Subsystem.<Имя>` у верхнеуровневой и цепочка
    //     родителей `Subsystem.<Родитель>.Subsystem.<Имя>` у вложенной — та же
    //     форма, что в правах ролей и описи выгрузки (#120).
    //   * `exchange_plan_content`      — план обмена → объект состава.
    //     `from_object` = `ExchangePlan.<Имя>`.
    //   * `defined_type_content`       — определяемый тип → конкретный тип.
    //     `from_object` = `DefinedType.<Имя>`.
    //   * `functional_option_content`  — ФО → объект/реквизит её состава
    //     (`<Content>`, W1). `from_object` = `FunctionalOption.<Имя>`.
    //   * `functional_option_location` — ФО → объект хранения значения
    //     (константа/ресурс регистра). `from_object` = `FunctionalOption.<Имя>`,
    //     `from_path` — полный путь хранения из `<Location>`.
    //
    // `is_composite` — ребро из составного типа (перечислено несколько
    // конкретных типов). `is_universal` — обобщённый тип, схлопнут в
    // *-узел (терминал обхода; защита от fan-out 2000+ и зашумления).
    //
    // Граница конкретный/обобщённый — КАЧЕСТВЕННАЯ, по форме типа в XML:
    // есть имя после `Ref.` → конкретное ребро (хоть 20 в составном);
    // имени нет (`cfg:CatalogRef`, `cfg:AnyRef`) → один *-узел.
    //
    // UNIQUE предотвращает дубликаты при повторном `index_extras`.
    "
    CREATE TABLE IF NOT EXISTS data_links (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        from_object TEXT NOT NULL,
        from_path TEXT NOT NULL,
        to_object TEXT NOT NULL,
        link_kind TEXT NOT NULL,
        is_composite INTEGER NOT NULL DEFAULT 0,
        is_universal INTEGER NOT NULL DEFAULT 0,
        -- to_object_key = lower(to_object): регистронезависимый реверс-поиск по
        -- кириллице (SQLite lower() её не берёт — считаем в Rust), используется
        -- find_references.data_refs. Заполняется при наполнении data_links.
        to_object_key TEXT NOT NULL DEFAULT '',
        UNIQUE(repo, from_object, from_path, to_object)
    );
    ",
    // idx_dl_from — прямой обход «на что ссылается X» (get_data_links out).
    "CREATE INDEX IF NOT EXISTS idx_dl_from ON data_links(repo, from_object);",
    // idx_dl_to — обратный обход «кто ссылается на X» (get_data_links in).
    "CREATE INDEX IF NOT EXISTS idx_dl_to ON data_links(repo, to_object);",
    // idx_dl_to_key — регистронезависимый реверс по lower(to_object) (find_references).
    "CREATE INDEX IF NOT EXISTS idx_dl_to_key ON data_links(repo, to_object_key);",

    // ── direct_edge_files ─────────────────────────────────────────────────
    // Привязка direct-рёбер графа вызовов к файлам-источникам. Нужна ТОЛЬКО
    // для инкрементального per-file обновления: `proc_call_graph` хранит
    // direct-рёбра дедуплицированно, по голым именам, без файла — поэтому
    // при правке одного .bsl нельзя узнать, какие рёбра «его». Эта таблица
    // помнит, какие рёбра (caller→callee) даёт каждый файл, и позволяет
    // обновлять граф точечно: удалить прежние рёбра файла, добавить новые,
    // не трогая остальной граф (см. `update_call_graph_direct_for_file`).
    //
    // Строка на ребро файла: (repo, caller, callee, source_file). При правке
    // одного .bsl читаем прежние рёбра файла (по source_file), сносим их,
    // пишем новые из `calls` — точечно, не трогая остальной граф.
    // «Прежние» рёбра нельзя взять из `calls` (её базовый индексатор обновляет
    // ДО нашего шага), поэтому нужна отдельная таблица. proc_call_graph
    // остаётся дедуплицированной — find_path_bsl не затронут. Заполняется при
    // полном построении (`build_call_graph`).
    "
    CREATE TABLE IF NOT EXISTS direct_edge_files (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        caller TEXT NOT NULL,
        callee TEXT NOT NULL,
        source_file TEXT NOT NULL,
        UNIQUE(repo, caller, callee, source_file)
    );
    ",
    // Прежние рёбра файла + per-file DELETE при обновлении/удалении файла.
    "CREATE INDEX IF NOT EXISTS idx_def_source ON direct_edge_files(repo, source_file);",

    // ── module_variable_users / module_variable_state ─────────────────────
    // Правило (е): вызовы фабрики `Квалификатор.ОбщийМодуль("Имя")` (или `"Вид.Имя"`) по
    // процедурам (ключи квалификатора, литерала-аргумента и переменной, в которую
    // кладётся результат; `*` — не разобрано) и то, от чего адрес зависит
    // вне файла вызывающего: модули-фабрики и глобальные переменные. По ним
    // пакет находит процедуры других файлов, адрес которых изменила правка
    // общего модуля или модуля менеджера, без чтения их тел. Заполняются при полном построении,
    // пакет обновляет строки своих файлов.
    "
    CREATE TABLE IF NOT EXISTS module_variable_users (
        repo TEXT NOT NULL,
        file TEXT NOT NULL,
        caller TEXT NOT NULL,
        qualifier TEXT NOT NULL,
        literal TEXT NOT NULL,
        variable TEXT NOT NULL,
        UNIQUE(repo, file, caller, qualifier, literal, variable)
    );
    ",
    // Кто кладёт этот модуль в переменную: без индекса `get_callers` читал бы таблицу
    // целиком на каждый вопрос. Без `repo`: иначе его могли бы взять запросы, которым
    // нужна вся таблица.
    "CREATE INDEX IF NOT EXISTS idx_mvu_literal ON module_variable_users(literal);",
    "
    CREATE TABLE IF NOT EXISTS module_variable_state (
        repo TEXT NOT NULL,
        kind TEXT NOT NULL,
        key TEXT NOT NULL,
        PRIMARY KEY (repo, kind, key)
    );
    ",

    // ── role_rights ───────────────────────────────────────────────────────
    // Права ролей конфигурации: одна строка = одно granted-право пары
    // роль↔объект. Источник — `Roles/<Имя>/Ext/Rights.xml` (парсит
    // `xml::metadata_refs::parse_role_rights`). Хранятся только включённые
    // права (`<value>true</value>`).
    //
    // Право — это атрибут пары (роль, объект), а не ссылка объект→объект,
    // поэтому отдельная таблица, а не `link_kind` в `data_links` (решение
    // дизайна #1475: data_links — однородный граф объект↔объект).
    //
    //   * `role_name`   — имя роли (`ДобавлениеИзменениеДокументов`).
    //   * `object_name` — полное имя объекта (`Document.X`, `Configuration.Y`).
    //   * `right_name`  — имя права (`Read`, `Insert`, `Posting`, `ThinClient`).
    //
    // UNIQUE защищает от дублей при повторном `index_extras`.
    "
    CREATE TABLE IF NOT EXISTS role_rights (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        role_name TEXT NOT NULL,
        object_name TEXT NOT NULL,
        right_name TEXT NOT NULL,
        -- object_name_key = lower(object_name): регистронезависимый поиск прав
        -- по объекту (кириллица — в Rust), используется find_references.role_rights.
        object_name_key TEXT NOT NULL DEFAULT '',
        UNIQUE(repo, role_name, object_name, right_name)
    );
    ",
    // idx_rr_object — «какие роли дают права на объект X» (основной hot path).
    "CREATE INDEX IF NOT EXISTS idx_rr_object ON role_rights(repo, object_name);",
    // idx_rr_object_key — регистронезависимый поиск прав по lower(object_name).
    "CREATE INDEX IF NOT EXISTS idx_rr_object_key ON role_rights(repo, object_name_key);",
    // idx_rr_role — «что разрешает роль X».
    "CREATE INDEX IF NOT EXISTS idx_rr_role ON role_rights(repo, role_name);",
    "CREATE TABLE IF NOT EXISTS role_rights_flags (
        repo TEXT NOT NULL,
        role_name TEXT NOT NULL,
        set_for_new_objects INTEGER NOT NULL,
        set_for_attributes_by_default INTEGER NOT NULL,
        independent_rights_of_child_objects INTEGER NOT NULL,
        PRIMARY KEY (repo, role_name)
    );",
    "CREATE TABLE IF NOT EXISTS role_rights_details (
        repo TEXT NOT NULL,
        role_name TEXT NOT NULL,
        object_name TEXT NOT NULL,
        object_name_key TEXT NOT NULL,
        right_name TEXT NOT NULL,
        granted INTEGER NOT NULL,
        PRIMARY KEY (repo, role_name, object_name, right_name, granted)
    );",
    "CREATE INDEX IF NOT EXISTS idx_rrd_object ON role_rights_details(repo, object_name_key);",

    // ── metadata_parse_issues ─────────────────────────────────────────────
    // Признак неполного разбора XML выгрузки (#138): файл прочитан или разобран
    // не до конца, и данные по нему частичные, а не пустые или полные.
    //
    //   * `path`    — путь файла от корня репозитория (forward slash).
    //   * `layer`   — `rights` (права роли) | `object` (структура объекта) |
    //                 `configuration` (состав из `Configuration.xml`) |
    //                 `subscription` (описание подписки на событие).
    //   * `owner`   — имя роли или подписки, полное имя объекта (`Catalog.X`),
    //                 у состава — `Configuration`.
    //   * `message` — что именно сломалось.
    //
    // Строку снимает успешный повторный разбор того же файла и полный пересбор
    // слоя. База прежней версии без таблицы читается как «признаков нет».
    "CREATE TABLE IF NOT EXISTS metadata_parse_issues (
        repo TEXT NOT NULL,
        path TEXT NOT NULL,
        layer TEXT NOT NULL,
        owner TEXT NOT NULL,
        message TEXT NOT NULL,
        PRIMARY KEY (repo, path, layer)
    );",
    "CREATE INDEX IF NOT EXISTS idx_mpi_owner ON metadata_parse_issues(repo, layer, owner);",

    // ── metadata_code_usages ──────────────────────────────────────────────
    // Обратный индекс использований объектов метаданных В КОДЕ (.bsl). Одна
    // строка = одно обращение. КОД-производная (в отличие от data_links —
    // декларативных ссылок из XML): наполняется лёгким source-aware regex-слоем
    // по телам модулей (`code_usages::extract_code_usages`).
    //
    //   * `object_ref`     — канонический объект (`Document.РеализацияТоваровУслуг`).
    //   * `object_ref_key` — `lower(object_ref)` для индексного поиска без UDF
    //     (точное сравнение по кириллице).
    //   * `member_path`    — имя ТЧ для `query` (3-й сегмент пути), имя макета
    //     для `template_call`/`common_template_call`, иначе NULL.
    //   * `usage_kind`     — `manager` (Документы.X) | `ref_type` ("ДокументСсылка.X")
    //     | `query` (путь метаданных в тексте запроса) | `template_call`
    //     (`ПолучитьМакет("X")`, object_ref = "Template") | `common_template_call`
    //     (`ПолучитьОбщийМакет("X")`, object_ref = "CommonTemplate") |
    //     `template_call_via_manager` (`Справочники.X.ПолучитьМакет("Y")`,
    //     object_ref = владелец `Catalog.X`) | `template_call_via_receiver`
    //     (метод-форма с нераспознанным приёмником — счётчик непокрытой формы) |
    //     `common_picture`/`style_item` (общие картинки и элементы стиля) |
    //     `common_module_via_literal` (`ОбщийМодуль("X")`/`CommonModule("X")`,
    //     object_ref = "CommonModule.X") | `form_via_literal` (полное имя формы
    //     прямым аргументом `ОткрытьФорму`/`ПолучитьФорму`, member_path =
    //     `Form.<Имя>` или имя стандартной формы) | `predefined_via_literal`
    //     (аргумент `ПредопределенноеЗначение`, member_path — имя значения) (#121) |
    //     `data_lock_via_literal` (аргумент `Добавить` у переменной
    //     `Новый БлокировкаДанных`) | `full_name_via_literal` (прочая строка,
    //     целиком равная полному имени, вне текста запроса); полное имя формы
    //     отдельной строкой или с переносом аргумента — тоже `form_via_literal` (#129).
    //   * `file_path`      — путь модуля относительно корня репо (forward slash).
    //   * `line`           — номер строки (1-based).
    //
    // Без UNIQUE: один объект может упоминаться многократно (в т.ч. в одной
    // строке). Идемпотентность — через DELETE по repo (полный пересбор) или по
    // file_path (инкремент) перед INSERT.
    "
    CREATE TABLE IF NOT EXISTS metadata_code_usages (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        object_ref TEXT NOT NULL,
        object_ref_key TEXT NOT NULL,
        member_path TEXT,
        usage_kind TEXT NOT NULL,
        file_path TEXT NOT NULL,
        line INTEGER NOT NULL
    );
    ",
    // idx_mcu_ref — «где в коде используется объект X» (основной hot path).
    "CREATE INDEX IF NOT EXISTS idx_mcu_ref ON metadata_code_usages(repo, object_ref_key);",
    // idx_mcu_file — per-file DELETE при инкрементальном обновлении модуля.
    "CREATE INDEX IF NOT EXISTS idx_mcu_file ON metadata_code_usages(repo, file_path);",

    // ── dcs_schemas ───────────────────────────────────────────────────────
    // Макеты «Схема компоновки данных» (СКД) — по одной строке на макет.
    // Источник — файл содержимого макета (`Templates/<Имя>/Ext/Template.xml`
    // формата Конфигуратора, `Templates/<Имя>/Template.dcs` выгрузки 1C:EDT,
    // `CommonTemplates/<Имя>/Ext/Template.xml` и `CommonTemplates/<Имя>/Template.dcs`
    // общих макетов), который разбирает `xml::dcs::parse_dcs`.
    //
    // Зачем отдельная таблица: без неё вопрос «что считает отчёт и какие поля
    // он отдаёт» решается чтением Template.xml по кускам — файл на десятки
    // килобайт и с десятком секций. Здесь схема лежит разобранной, а рёбра
    // `dcs_query` (link_kind в `data_links`) связывают макет с объектами,
    // которые он читает в текстах запросов.
    //
    //   * `template_full_name` — полное имя макета как строка перечня объектов:
    //     `<Владелец>.Template.<Имя>` для макета объекта и `CommonTemplate.<Имя>`
    //     для общего макета (у общих макетов своего объекта-владельца в
    //     выгрузке нет — путь `CommonTemplates/<Имя>` не привязан к объекту).
    //   * `owner_full_name` — владелец: `<MetaType>.<Имя>` для макета объекта.
    //     У общего макета владельцем записан ОН САМ (`CommonTemplate.<Имя>`):
    //     так же пишется `from_object` его рёбер `dcs_query`, поэтому владелец
    //     макета и источник рёбер совпадают и удаление по владельцу работает
    //     единообразно (решение зафиксировано здесь, чтобы не расходилось).
    //   * `content_file` — путь файла содержимого относительно корня репо
    //     (`files.path`); NULL, если файла в выгрузке нет.
    //   * `data_sets_json` … `variants_json` — разобранные секции схемы в JSON.
    //     В `data_sets_json` текстов запросов НЕТ (`query: null` у всех наборов):
    //     текст живёт только в `dcs_datasets.query_text`, чтобы не дублировать
    //     десятки килобайт. `*_count` — размеры секций ДО сериализации, по ним
    //     инструмент отвечает счётчиками, не разбирая JSON.
    //   * `templates_count` — сколько макетов оформления объявлено в схеме
    //     (их содержимое `.mxlx`/`.mxl` в индекс не берётся).
    //   * `nested_schemas_json` — вложенные схемы (`<nestedSchema>`) со своими
    //     секциями, рекурсивно; наборы без текстов запросов. Секции и счётчики
    //     выше относятся только к корневой схеме макета.
    //
    // UNIQUE(repo, template_full_name): полное имя макета — его канонический
    // идентификатор в перечне (`metadata_objects.full_name`), и повторный
    // проход обязан пере-собирать ту же схему, а не плодить дубли.
    "
    CREATE TABLE IF NOT EXISTS dcs_schemas (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        template_full_name TEXT NOT NULL,
        owner_full_name TEXT NOT NULL,
        title TEXT,
        content_file TEXT,
        data_sets_json TEXT,
        links_json TEXT,
        calculated_fields_json TEXT,
        totals_json TEXT,
        parameters_json TEXT,
        variants_json TEXT,
        templates_count INTEGER NOT NULL DEFAULT 0,
        data_sets_count INTEGER NOT NULL DEFAULT 0,
        fields_count INTEGER NOT NULL DEFAULT 0,
        links_count INTEGER NOT NULL DEFAULT 0,
        calculated_fields_count INTEGER NOT NULL DEFAULT 0,
        totals_count INTEGER NOT NULL DEFAULT 0,
        parameters_count INTEGER NOT NULL DEFAULT 0,
        variants_count INTEGER NOT NULL DEFAULT 0,
        nested_schemas_json TEXT,
        UNIQUE(repo, template_full_name)
    );
    ",
    // idx_dcs_owner — «какие СКД у объекта» (вход инструмента по владельцу).
    "CREATE INDEX IF NOT EXISTS idx_dcs_owner ON dcs_schemas(repo, owner_full_name);",

    // ── dcs_datasets ──────────────────────────────────────────────────────
    // Наборы данных схемы компоновки — по строке на набор. Плоский список:
    // вложенные наборы объединения (`items`) лежат тут же и ссылаются на
    // родителя через `parent_set`. Нужны отдельно от `dcs_schemas`, потому
    // что по ним ведётся поиск текстов запросов и строится дерево наборов
    // в ответе `get_dcs_schema` (порядок — по rowid, т.е. по файлу).
    //
    //   * `data_set_name` — имя набора (`<name>`).
    //   * `kind` — вид набора по `xsi:type`: `query` | `object` | `union`.
    //   * `data_source` / `object_name` — источник данных и имя объекта
    //     метаданных (у набора-объекта).
    //   * `query_text` — текст запроса набора как есть. ЕДИНСТВЕННОЕ место,
    //     где он хранится (в `dcs_schemas.data_sets_json` его нет).
    //   * `fields_json` — поля набора (имя, представление, тип, роль, папка);
    //     поля из папок лежат в том же плоском списке с `is_folder`.
    //   * `parent_set` — имя родителя для SQL-клиентов; `parent_id` —
    //     идентификатор его строки. В XML имена наборов могут повторяться.
    //   * `nested_schema` — путь вложенной схемы, которой принадлежит набор
    //     (имена `<nestedSchema>` от корня через точку); `''` — корневая схема.
    // Перед записью строки макета удаляются целиком в той же транзакции.
    DCS_DATASETS_DDL,
    DCS_DATASETS_INDEX,
];

const DCS_DATASETS_DDL: &str = "
     CREATE TABLE IF NOT EXISTS dcs_datasets (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        repo TEXT NOT NULL,
        template_full_name TEXT NOT NULL,
        data_set_name TEXT NOT NULL,
        kind TEXT NOT NULL DEFAULT 'query',
        data_source TEXT,
        object_name TEXT,
        query_text TEXT,
        fields_json TEXT,
         parent_set TEXT NOT NULL DEFAULT '',
         parent_id INTEGER,
         nested_schema TEXT NOT NULL DEFAULT ''
    );
     ";
const DCS_DATASETS_INDEX: &str =
    "CREATE INDEX IF NOT EXISTS idx_dcs_ds_template ON dcs_datasets(repo, template_full_name);";

fn migrate_dcs_datasets(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    let columns = conn
        .prepare("PRAGMA table_info(dcs_datasets)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if columns.is_empty() || columns.iter().any(|name| name == "parent_id") {
        return Ok(());
    }

    // SQLite не позволяет снять табличный UNIQUE через ALTER. Сохраняем id
    // и порядок старых строк; старое дерево читается по parent_set.
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch("ALTER TABLE dcs_datasets RENAME TO dcs_datasets_previous;")?;
    tx.execute_batch(DCS_DATASETS_DDL)?;
    tx.execute_batch(
        "INSERT INTO dcs_datasets
         (id, repo, template_full_name, data_set_name, kind, data_source, object_name,
          query_text, fields_json, parent_set)
         SELECT id, repo, template_full_name, data_set_name, kind, data_source, object_name,
                query_text, fields_json, parent_set
         FROM dcs_datasets_previous;
         DROP TABLE dcs_datasets_previous;",
    )?;
    tx.execute_batch(DCS_DATASETS_INDEX)?;
    tx.commit()?;
    Ok(())
}

/// Идемпотентная миграция существующей БД до текущей схемы расширений.
/// Догоняет `*_key`-колонки, добавленные позже создания таблиц: `CREATE TABLE
/// IF NOT EXISTS` не добавляет колонку в уже существующую таблицу, а следующий
/// `CREATE INDEX` по отсутствующей колонке рвёт весь DDL-батч
/// `apply_schema_extensions`. Вызывать ДО применения `SCHEMA_EXTENSIONS`.
/// Безопасно на свежей БД (таблиц ещё нет — ALTER пропускается) и при повторе.
pub fn migrate_extensions(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    migrate_dcs_datasets(conn)?;
    // Принадлежность набора вложенной схеме (#126). Старые строки — корневые.
    ensure_column(
        conn,
        "dcs_datasets",
        "nested_schema",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column(conn, "dcs_schemas", "nested_schemas_json", "TEXT")?;
    migrate_event_subscriptions(conn)?;
    // Признак подписки, заимствованной расширением.
    ensure_column(
        conn,
        "event_subscriptions",
        "adopted",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        conn,
        "metadata_forms",
        "source_paths_json",
        "TEXT NOT NULL DEFAULT '[]'",
    )?;
    ensure_column(conn, "metadata_forms", "parse_errors_json", "TEXT")?;
    ensure_column(
        conn,
        "data_links",
        "to_object_key",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column(
        conn,
        "role_rights",
        "object_name_key",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    // Владелец объекта (base '' / Extensions/<EF_X>) для diff-удаления перечня.
    ensure_column(
        conn,
        "metadata_objects",
        "sub_config",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    // Ключ имени объекта для регистронезависимого резолва на входе инструментов.
    ensure_column(
        conn,
        "metadata_objects",
        "full_name_key",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    // Подписи синонима по языкам (#123): старый индекс получает пустую колонку,
    // заполнит её следующая индексация. Повторный вызов — no-op.
    ensure_column(conn, "metadata_objects", "synonyms_json", "TEXT")?;
    backfill_metadata_object_keys(conn)?;
    ensure_trigram_tokenizer(conn)?;
    // Индекс по `call_type` раньше покрывал ВСЕ рёбра (миллионы на большой
    // конфигурации) и строился секунды на каждом пересборе графа. Он нужен
    // только НЕ-direct слоям — те удаляются и пересобираются по `call_type`.
    // Заменяем частичным индексом; старый (база прежней версии) убираем.
    // Таблицы может не быть (тесты на частичную схему) — тогда пропускаем.
    let pcg_exists: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='proc_call_graph'",
        [],
        |r| r.get(0),
    )?;
    if pcg_exists > 0 {
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_pcg_call_type;
             DROP INDEX IF EXISTS idx_pcg_repo;
             DROP INDEX IF EXISTS idx_pcg_callee_name;
             CREATE INDEX IF NOT EXISTS idx_pcg_call_type_nd ON proc_call_graph(repo, call_type) \
               WHERE call_type <> 'direct';",
        )?;
    }
    // Индекс перехватчиков расширений живёт здесь, а не в `SCHEMA_EXTENSIONS`:
    // тот DDL-батч применяется и на голой in-memory БД тестов, где ядровой
    // таблицы `functions` ещё нет (как и у блока выше — см. комментарий про
    // частичную схему). Продовый путь `daemon_core/worker.rs` и `cli.rs` зовёт
    // `migrate_schema` непосредственно перед `apply_schema_extensions`, так что
    // индекс на боевой БД появляется при том же открытии.
    //
    // Функции, перекрывающие процедуры основной конфигурации (расширения): их
    // единицы на сотни тысяч функций, а слой `extension_override` графа
    // пересобирается на каждой правке модуля. Без индекса — просмотр всех
    // функций (замер: 1,9 с на холодной базе, 0,3 с на горячей). Массовая
    // загрузка ядра индекс не снимает (удаляет свои индексы по списку имён).
    let functions_exists: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='functions'",
        [],
        |r| r.get(0),
    )?;
    if functions_exists > 0 {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_functions_override ON functions(override_target, name) \
               WHERE override_type IS NOT NULL;",
        )?;
    }
    Ok(())
}

/// Preserve the old rows while changing the uniqueness scope. The new data
/// version marks indexes that still need sets and configuration owners rebuilt.
fn migrate_event_subscriptions(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='event_subscriptions' AND type='table')",
        [], |r| r.get(0),
    )?;
    if !exists {
        return Ok(());
    }
    let mut columns = conn.prepare("PRAGMA table_info(event_subscriptions)")?;
    let has_owner = columns
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|s| s == "owner");
    drop(columns);
    if has_owner {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch("ALTER TABLE event_subscriptions RENAME TO event_subscriptions_legacy;")?;
    tx.execute_batch(EVENT_SUBSCRIPTIONS_DDL)?;
    tx.execute_batch("INSERT INTO event_subscriptions
        (id,repo,name,event,handler_module,handler_proc,sources_json)
        SELECT id,repo,name,event,handler_module,handler_proc,sources_json FROM event_subscriptions_legacy;
        DROP TABLE event_subscriptions_legacy;")?;
    tx.commit()?;
    Ok(())
}

/// Заполнить `metadata_objects.full_name_key = lower(full_name)` там, где он
/// пуст. Вызывается и из миграции, и после наполнения перечня объектов при
/// индексации. SQLite `lower()` кириллицу не сворачивает — считаем в Rust
/// (та же нормализация, что у `to_object_key`).
///
/// Идемпотентно: трогает только строки с пустым ключом, поэтому повторный
/// вызов на заполненной базе стоит один SELECT без строк. Благодаря вызову из
/// миграции уже проиндексированные базы получают ключи при первом открытии
/// новым бинарником — переиндексация для этого не нужна.
pub fn backfill_metadata_object_keys(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let table_exists: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='metadata_objects'",
        [],
        |r| r.get(0),
    )?;
    if table_exists == 0 {
        return Ok(());
    }
    let pending: Vec<(i64, String)> = {
        let mut sel = conn.prepare(
            "SELECT id, full_name FROM metadata_objects \
             WHERE full_name_key = '' AND full_name <> ''",
        )?;
        let rows = sel.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if pending.is_empty() {
        return Ok(());
    }
    // Из миграции функция зовётся вне транзакции, и на десятках тысяч объектов
    // автокоммит на каждой строке растянул бы старт на секунды. Из индексации —
    // наоборот, транзакция уже открыта, и второй BEGIN был бы ошибкой.
    let own_tx = conn.is_autocommit();
    if own_tx {
        conn.execute_batch("BEGIN")?;
    }
    let res = (|| -> rusqlite::Result<()> {
        let mut upd =
            conn.prepare("UPDATE metadata_objects SET full_name_key = ?2 WHERE id = ?1")?;
        for (id, full_name) in pending {
            upd.execute(rusqlite::params![id, full_name.to_lowercase()])?;
        }
        Ok(())
    })();
    if own_tx {
        let _ = conn.execute_batch(if res.is_ok() { "COMMIT" } else { "ROLLBACK" });
    }
    res
}

/// Миграция 0.30.0: FTS-индекс термов на trigram-токенайзер. У существующей
/// БД `CREATE VIRTUAL TABLE IF NOT EXISTS` токенайзер не поменяет — проверяем
/// DDL в sqlite_master и при несовпадении пересоздаём таблицу + rebuild из
/// content-таблицы (`procedure_enrichment`). Триггеры живут на
/// content-таблице и пересоздания не требуют. На свежей БД (FTS ещё нет) —
/// no-op: создаст `SCHEMA_EXTENSIONS` сразу с trigram.
fn ensure_trigram_tokenizer(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    use rusqlite::OptionalExtension;
    let ddl: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='fts_procedure_enrichment'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(ddl) = ddl {
        if !ddl.contains("trigram") {
            conn.execute_batch(
                "DROP TABLE fts_procedure_enrichment;
                 CREATE VIRTUAL TABLE fts_procedure_enrichment USING fts5(
                     terms,
                     content='procedure_enrichment',
                     content_rowid='id',
                     tokenize='trigram'
                 );
                 INSERT INTO fts_procedure_enrichment(fts_procedure_enrichment) VALUES('rebuild');",
            )?;
            tracing::info!("fts_procedure_enrichment: мигрирован на trigram-токенайзер");
        }
    }
    Ok(())
}

/// `ALTER TABLE <table> ADD COLUMN <column> <decl>` — только если таблица уже
/// существует и колонки в ней нет. На свежей БД (таблицы ещё нет) — no-op:
/// колонку создаст `CREATE TABLE` из `SCHEMA_EXTENSIONS`.
fn ensure_column(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
    decl: &str,
) -> anyhow::Result<()> {
    let table_exists: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [table],
        |r| r.get(0),
    )?;
    if table_exists == 0 {
        return Ok(());
    }
    let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{}\")", table))?;
    let has_column = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(Result::ok)
        .any(|name| name == column);
    drop(stmt);
    if !has_column {
        conn.execute_batch(&format!(
            "ALTER TABLE \"{}\" ADD COLUMN \"{}\" {};",
            table, column, decl
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn column_exists(conn: &Connection, table: &str, column: &str) -> bool {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info(\"{}\")", table))
            .unwrap();
        let found = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .any(|n| n == column);
        found
    }

    #[test]
    fn migrate_extensions_backfills_missing_key_column() {
        // Симуляция старой БД (как 0.20.0): data_links без to_object_key,
        // role_rights ещё нет. migrate_extensions + SCHEMA_EXTENSIONS не должны
        // падать, а колонка/индекс по *_key — появиться.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE data_links (
                repo TEXT NOT NULL, from_object TEXT NOT NULL, from_path TEXT,
                to_object TEXT NOT NULL, link_kind TEXT NOT NULL,
                is_composite INTEGER NOT NULL DEFAULT 0,
                is_universal INTEGER NOT NULL DEFAULT 0,
                UNIQUE(repo, from_object, from_path, to_object));",
        )
        .unwrap();
        assert!(!column_exists(&conn, "data_links", "to_object_key"));

        super::migrate_extensions(&conn).unwrap();
        for ddl in SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl)
                .expect("DDL после migrate_extensions не должен падать");
        }
        assert!(column_exists(&conn, "data_links", "to_object_key"));

        let idx: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='idx_dl_to_key'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx, 1, "idx_dl_to_key должен создаться после миграции");

        // role_rights создалась штатно и колонка object_name_key на месте.
        assert!(column_exists(&conn, "role_rights", "object_name_key"));

        // Идемпотентность: повтор миграции — no-op, не падает.
        super::migrate_extensions(&conn).unwrap();
    }

    #[test]
    fn migrate_extensions_adds_and_backfills_full_name_key() {
        // Симуляция уже проиндексированной БД: metadata_objects без ключа имени.
        // Миграция обязана добавить колонку И заполнить её для существующих
        // строк — иначе резолв имени заработал бы только после переиндексации.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata_objects (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                repo TEXT NOT NULL, full_name TEXT NOT NULL, meta_type TEXT NOT NULL,
                name TEXT NOT NULL, synonym TEXT, attributes_json TEXT,
                UNIQUE(repo, full_name));",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO metadata_objects (repo, full_name, meta_type, name) \
             VALUES ('default', 'Catalog.Организации', 'Catalog', 'Организации')",
            [],
        )
        .unwrap();
        assert!(!column_exists(&conn, "metadata_objects", "full_name_key"));

        super::migrate_extensions(&conn).unwrap();
        for ddl in SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl)
                .expect("DDL после migrate_extensions не должен падать");
        }
        assert!(column_exists(&conn, "metadata_objects", "full_name_key"));

        // Ключ посчитан в Rust: SQLite lower() кириллицу не сворачивает.
        let key: String = conn
            .query_row(
                "SELECT full_name_key FROM metadata_objects WHERE full_name = 'Catalog.Организации'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(key, "catalog.организации");

        let idx: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='idx_mo_full_key'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx, 1, "idx_mo_full_key должен создаться после миграции");

        // Идемпотентность: повтор ничего не портит.
        super::migrate_extensions(&conn).unwrap();
        let still: String = conn
            .query_row(
                "SELECT full_name_key FROM metadata_objects WHERE full_name = 'Catalog.Организации'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still, "catalog.организации");
    }

    #[test]
    fn migrate_extensions_adds_sub_config_column() {
        // Симуляция БД от бинарника до внедрения sub_config: metadata_objects
        // без колонки sub_config. migrate_extensions обязан её добавить (ALTER),
        // а последующий DDL-батч SCHEMA_EXTENSIONS — не падать.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata_objects (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                repo TEXT NOT NULL, full_name TEXT NOT NULL,
                meta_type TEXT NOT NULL, name TEXT NOT NULL,
                synonym TEXT, attributes_json TEXT,
                UNIQUE(repo, full_name));",
        )
        .unwrap();
        assert!(!column_exists(&conn, "metadata_objects", "sub_config"));

        super::migrate_extensions(&conn).unwrap();
        for ddl in SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl)
                .expect("DDL после migrate_extensions не должен падать");
        }
        assert!(column_exists(&conn, "metadata_objects", "sub_config"));

        // Дефолт '' — существующие строки получают пустого владельца (база).
        conn.execute(
            "INSERT INTO metadata_objects (repo, full_name, meta_type, name) \
             VALUES ('ut', 'Catalog.Контрагенты', 'Catalog', 'Контрагенты')",
            [],
        )
        .unwrap();
        let owner: String = conn
            .query_row(
                "SELECT sub_config FROM metadata_objects WHERE full_name = 'Catalog.Контрагенты'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            owner, "",
            "новая строка без sub_config → владелец база ('')"
        );

        // Идемпотентность: повтор миграции — no-op, не падает.
        super::migrate_extensions(&conn).unwrap();
    }

    #[test]
    fn migrate_extensions_adds_synonyms_json_keeping_synonym() {
        // Индекс до #123: колонки подписей по языкам нет. Миграция добавляет её
        // пустой, основной синоним и прочие данные строк не трогает; повтор — no-op.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata_objects (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                repo TEXT NOT NULL, full_name TEXT NOT NULL,
                meta_type TEXT NOT NULL, name TEXT NOT NULL,
                synonym TEXT, attributes_json TEXT,
                UNIQUE(repo, full_name));
             INSERT INTO metadata_objects (repo, full_name, meta_type, name, synonym)
             VALUES ('default', 'Catalog.Склады', 'Catalog', 'Склады', 'Места хранения');",
        )
        .unwrap();
        assert!(!column_exists(&conn, "metadata_objects", "synonyms_json"));

        for _ in 0..2 {
            super::migrate_extensions(&conn).unwrap();
            for ddl in SCHEMA_EXTENSIONS {
                conn.execute_batch(ddl)
                    .expect("DDL после migrate_extensions не должен падать");
            }
        }
        assert!(column_exists(&conn, "metadata_objects", "synonyms_json"));
        let (synonym, labels): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT synonym, synonyms_json FROM metadata_objects \
                 WHERE full_name = 'Catalog.Склады'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(synonym.as_deref(), Some("Места хранения"));
        assert_eq!(labels, None);
    }

    #[test]
    fn fresh_schema_has_sub_config_column() {
        // Свежая БД: колонку создаёт сразу CREATE TABLE из SCHEMA_EXTENSIONS,
        // без ALTER.
        let conn = Connection::open_in_memory().unwrap();
        for ddl in SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        assert!(column_exists(&conn, "metadata_objects", "sub_config"));
        assert!(column_exists(&conn, "metadata_objects", "synonyms_json"));
    }

    #[test]
    fn schema_extensions_apply_cleanly() {
        let conn = Connection::open_in_memory().unwrap();
        for ddl in SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).expect("DDL должен выполниться");
        }
        // Идемпотентность — повторный execute не должен валиться.
        for ddl in SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl)
                .expect("DDL должен быть идемпотентным");
        }
    }

    #[test]
    fn proc_call_graph_unique_constraint_works() {
        let conn = Connection::open_in_memory().unwrap();
        for ddl in SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        // Первая вставка — ОК.
        conn.execute(
            "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, call_type) \
             VALUES (?, ?, ?, ?)",
            rusqlite::params![
                "ut",
                "ОбщегоНазначенияСервер.Старт",
                "Логирование.Записать",
                "direct"
            ],
        )
        .unwrap();
        // Повтор — должен сломаться по UNIQUE(repo, caller, callee_name, call_type).
        let dup = conn.execute(
            "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, call_type) \
             VALUES (?, ?, ?, ?)",
            rusqlite::params![
                "ut",
                "ОбщегоНазначенияСервер.Старт",
                "Логирование.Записать",
                "direct"
            ],
        );
        assert!(dup.is_err());
        // А вот другой call_type на ту же пару — допустим (нет конфликта).
        conn.execute(
            "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, call_type) \
             VALUES (?, ?, ?, ?)",
            rusqlite::params![
                "ut",
                "ОбщегоНазначенияСервер.Старт",
                "Логирование.Записать",
                "subscription"
            ],
        )
        .unwrap();
    }

    #[test]
    fn procedure_enrichment_inserts_propagate_to_fts() {
        // Проверяем что insert в основную таблицу действительно синхронизирует
        // FTS через триггер pe_fts_insert. Если триггер не сработал — поиск
        // через MATCH не находит вставленные termы.
        let conn = Connection::open_in_memory().unwrap();
        for ddl in SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        conn.execute(
            "INSERT INTO procedure_enrichment (repo, proc_key, terms, signature, updated_at) \
             VALUES (?, ?, ?, ?, ?)",
            rusqlite::params![
                "ut",
                "ОбщегоНазначения.Старт",
                "запуск, инициализация, проведение",
                "openai_compatible:claude-haiku-4.5",
                0i64
            ],
        )
        .unwrap();

        // FTS-поиск по слову «проведение» — должен найти одну строку.
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fts_procedure_enrichment WHERE terms MATCH 'проведение'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 1,
            "FTS должна найти запись после insert через триггер"
        );

        // Совместный JOIN — типичный запрос tool'а search_terms.
        let row: (String, String, String) = conn
            .query_row(
                "SELECT pe.repo, pe.proc_key, pe.terms \
                 FROM fts_procedure_enrichment fts \
                 JOIN procedure_enrichment pe ON pe.id = fts.rowid \
                 WHERE fts.terms MATCH 'инициализация'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row.0, "ut");
        assert_eq!(row.1, "ОбщегоНазначения.Старт");
        assert!(row.2.contains("инициализация"));
    }

    #[test]
    fn procedure_enrichment_update_resyncs_fts() {
        // При UPDATE termов FTS должна перестраиваться: старое значение
        // больше не находится, новое — находится. Пара delete+insert
        // в триггере pe_fts_update обеспечивает это.
        let conn = Connection::open_in_memory().unwrap();
        for ddl in SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        conn.execute(
            "INSERT INTO procedure_enrichment (repo, proc_key, terms, signature, updated_at) \
             VALUES (?, ?, ?, ?, ?)",
            rusqlite::params!["ut", "М.П", "старое, удалить", "sig", 0i64],
        )
        .unwrap();
        conn.execute(
            "UPDATE procedure_enrichment SET terms = ? WHERE repo = ? AND proc_key = ?",
            rusqlite::params!["новое, обновлено", "ut", "М.П"],
        )
        .unwrap();

        let old_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fts_procedure_enrichment WHERE terms MATCH 'старое'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            old_hits, 0,
            "старое значение FTS должна удалить через триггер update"
        );
        let new_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fts_procedure_enrichment WHERE terms MATCH 'обновлено'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(new_hits, 1, "новое значение должно появиться в FTS");
    }

    #[test]
    fn migrate_to_trigram_rebuilds_fts() {
        // Эмуляция БД, созданной до 0.30.0: FTS на unicode61. После
        // migrate_extensions токенайзер должен стать trigram, индекс —
        // пересобраться из content-таблицы (substring-поиск работает).
        let conn = Connection::open_in_memory().unwrap();
        for ddl in SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        conn.execute_batch(
            "DROP TABLE fts_procedure_enrichment;
             CREATE VIRTUAL TABLE fts_procedure_enrichment USING fts5(
                 terms, content='procedure_enrichment', content_rowid='id',
                 tokenize='unicode61 remove_diacritics 1');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO procedure_enrichment (repo, proc_key, terms, signature, updated_at) \
             VALUES ('ut', 'A.bsl::P', 'уточнить данные по штрихкоду', 'mech:v1', 0)",
            [],
        )
        .unwrap();
        // На unicode61 substring НЕ матчится.
        let pre: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM fts_procedure_enrichment WHERE terms MATCH '\"трихкод\"'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        assert_eq!(pre, 0, "unicode61 не должен находить подстроку");

        migrate_extensions(&conn).unwrap();

        let ddl: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='fts_procedure_enrichment'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            ddl.contains("trigram"),
            "после миграции токенайзер trigram: {ddl}"
        );
        // Substring и словоформа находятся; индекс пересобран из content-таблицы.
        for q in ["трихкод", "штрихкоду", "УТОЧНИТЬ"] {
            let hits: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM fts_procedure_enrichment WHERE terms MATCH ?1",
                    [q],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(hits, 1, "trigram должен находить '{q}'");
        }
        // Повторный вызов — no-op (идемпотентность).
        migrate_extensions(&conn).unwrap();
    }

    #[test]
    fn embedding_meta_keeps_signatures() {
        // Минимальная проверка: таблица создана и принимает upsert по PK.
        let conn = Connection::open_in_memory().unwrap();
        for ddl in SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        conn.execute(
            "INSERT INTO embedding_meta (key, value) VALUES (?, ?)",
            rusqlite::params!["enrichment_signature", "openai_compatible:claude-haiku-4.5"],
        )
        .unwrap();
        // Повторный insert по тому же ключу должен ломаться (UNIQUE PK).
        let dup = conn.execute(
            "INSERT INTO embedding_meta (key, value) VALUES (?, ?)",
            rusqlite::params!["enrichment_signature", "иное-значение"],
        );
        assert!(dup.is_err(), "PK на key должен предотвращать дубль");
        // Корректное обновление — через REPLACE / ON CONFLICT.
        conn.execute(
            "INSERT INTO embedding_meta (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params!["enrichment_signature", "иное-значение"],
        )
        .unwrap();
        let v: String = conn
            .query_row(
                "SELECT value FROM embedding_meta WHERE key = ?",
                rusqlite::params!["enrichment_signature"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, "иное-значение");
    }

    #[test]
    fn metadata_objects_table_accepts_inserts() {
        let conn = Connection::open_in_memory().unwrap();
        for ddl in SCHEMA_EXTENSIONS {
            conn.execute_batch(ddl).unwrap();
        }
        conn.execute(
            "INSERT INTO metadata_objects (repo, full_name, meta_type, name, synonym, attributes_json) \
             VALUES (?, ?, ?, ?, ?, ?)",
            rusqlite::params!["ut", "Catalog.Контрагенты", "Catalog", "Контрагенты", "Контрагенты", "[]"],
        )
        .unwrap();

        // UNIQUE(repo, full_name) — повтор должен сломаться.
        let dup = conn.execute(
            "INSERT INTO metadata_objects (repo, full_name, meta_type, name) VALUES (?, ?, ?, ?)",
            rusqlite::params!["ut", "Catalog.Контрагенты", "Catalog", "Контрагенты"],
        );
        assert!(dup.is_err(), "UNIQUE-ограничение должно сработать");
    }

    /// Таблица подписок прежней версии (с владельцем, без признака
    /// заимствования) получает колонку `adopted`, строки остаются на месте.
    #[test]
    fn subscription_migration_adds_adopted_column() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE event_subscriptions (
            id INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL, name TEXT NOT NULL,
            event TEXT NOT NULL, handler_module TEXT NOT NULL, handler_proc TEXT NOT NULL,
            sources_json TEXT, owner TEXT NOT NULL DEFAULT '',
            source_path TEXT NOT NULL DEFAULT '', type_sets_json TEXT NOT NULL DEFAULT '[]',
            warnings_json TEXT NOT NULL DEFAULT '[]', UNIQUE(repo, owner, name));
            INSERT INTO event_subscriptions(repo,name,event,handler_module,handler_proc)
            VALUES('default','Подписка','ПриЗаписи','Модуль','Обработчик');",
        )
        .unwrap();
        assert!(!column_exists(&conn, "event_subscriptions", "adopted"));
        super::migrate_extensions(&conn).unwrap();
        super::migrate_extensions(&conn).unwrap();
        assert!(column_exists(&conn, "event_subscriptions", "adopted"));
        let adopted: i64 = conn
            .query_row(
                "SELECT adopted FROM event_subscriptions WHERE name='Подписка'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(adopted, 0);
    }

    #[test]
    fn subscription_migration_preserves_rows_and_separates_owners() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE event_subscriptions (
            id INTEGER PRIMARY KEY, repo TEXT NOT NULL, name TEXT NOT NULL,
            event TEXT NOT NULL, handler_module TEXT NOT NULL, handler_proc TEXT NOT NULL,
            sources_json TEXT, UNIQUE(repo,name));
            INSERT INTO event_subscriptions VALUES(7,'default','Same','OnWrite','Base','Proc','[]');").unwrap();
        super::migrate_event_subscriptions(&conn).unwrap();
        super::migrate_event_subscriptions(&conn).unwrap();
        conn.execute(
            "INSERT INTO event_subscriptions(repo,name,event,handler_module,handler_proc,owner)
            VALUES('default','Same','OnWrite','Extension','Proc','src/cfe/Test')",
            [],
        )
        .unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM event_subscriptions", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            conn.query_row(
                "SELECT handler_module FROM event_subscriptions WHERE id=7",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "Base"
        );
    }
}
