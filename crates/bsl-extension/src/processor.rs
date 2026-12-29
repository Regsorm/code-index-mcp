// `BslLanguageProcessor` — точка входа bsl-extension в систему расширений
// code-index. На этапе 2 содержит только идентичность (имя «bsl») и
// auto-detect по Configuration.xml. Парсер исходников .bsl/.os уже есть
// в core (`code_index_core::parser::bsl`); пробрасываем его без изменений
// — на этапе 3 парсер переедет сюда вместе с XML-парсером метаданных.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use code_index_core::extension::{IndexTool, LanguageProcessor, ParseExtrasCollector};
use code_index_core::parser::{bsl::BslParser, LanguageParser};
use code_index_core::storage::models::CallRecord;
use code_index_core::storage::Storage;

/// Процессор языка 1С BSL. Реализует `LanguageProcessor` для регистрации
/// в `bsl-indexer`. На этапе 2 минимален — без специфичных SQL-схем и
/// без `additional_tools`.
pub struct BslLanguageProcessor {
    parser: BslParser,
}

impl BslLanguageProcessor {
    pub fn new() -> Self {
        Self {
            parser: BslParser::new(),
        }
    }
}

impl Default for BslLanguageProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl LanguageProcessor for BslLanguageProcessor {
    fn name(&self) -> &str {
        "bsl"
    }

    fn parser(&self) -> Option<&dyn LanguageParser> {
        Some(&self.parser)
    }

    /// Auto-detect: наличие `Configuration.xml` в корне репо ЛИБО на
    /// глубине ≤ 2 уровней. Этот более либеральный маркер нужен для
    /// типичных multi-config git-репо вида:
    ///
    /// ```text
    /// MyRepo/
    /// ├── base/Configuration.xml          ← основная конфигурация
    /// ├── extensions/
    /// │   ├── EF_X/Configuration.xml      ← расширение
    /// │   └── EF_Y/Configuration.xml
    /// └── external/                        ← внешние обработки
    /// ```
    ///
    /// `index_extras` разбирает каждый найденный Configuration.xml как
    /// отдельный sub-config и собирает их объекты в одну таблицу
    /// `metadata_objects` (UNIQUE по `(repo, full_name)`, conflicts
    /// разрешаются `INSERT OR IGNORE` — заимствованные в расширениях
    /// объекты с тем же full_name пропускаются, base-версия сохраняется).
    ///
    /// Глубина ограничена 2 уровнями по двум причинам: (1) защита от
    /// случайных Configuration.xml глубоко внутри test-fixtures репо,
    /// (2) соответствие реальной layout-структуре git-репо 1С.
    fn detects(&self, repo_root: &Path) -> bool {
        // Быстрый путь: классическая single-config выгрузка.
        if repo_root.join("Configuration.xml").is_file() {
            return true;
        }
        // Выгрузка 1C:EDT: `Configuration.xml` в ней нет вообще, вместо него
        // `<...>/Configuration/Configuration.mdo`. Без этой ветки индексация
        // такой выгрузки без явного `language = "bsl"` молча остаётся без
        // schema_extensions, а весь разбор `.mdo` не запускается.
        if crate::xml::edt_mdo::detect_edt_src(repo_root).is_some() {
            return true;
        }
        // Рекурсивный путь — multi-config: base/, extensions/<name>/, ...
        let filter = crate::index_extras::DirFilter::load(repo_root);
        walkdir::WalkDir::new(repo_root)
            .max_depth(3) // root=0, depth=1=base/, depth=2=extensions/<name>/, depth=3=Configuration.xml
            .min_depth(2)
            .into_iter()
            .filter_entry(|e| filter.allows(e))
            .filter_map(|e| e.ok())
            .any(|e| e.file_type().is_file() && e.file_name().to_str() == Some("Configuration.xml"))
    }

    /// SQLite-расширения схемы для конфигураций 1С: `metadata_objects`,
    /// `metadata_forms`, `event_subscriptions`. Применяются один раз при
    /// первом открытии БД репо с `language = "bsl"` (точка применения —
    /// в core, через `Storage::apply_schema_extensions`, на этапе 4).
    fn schema_extensions(&self) -> &[&str] {
        crate::schema::SCHEMA_EXTENSIONS
    }

    /// Идемпотентно догнать схему существующей БД до текущей версии расширений
    /// (новые `*_key`-колонки) ДО `apply_schema_extensions` — иначе `CREATE INDEX`
    /// по отсутствующей колонке рвёт DDL-батч на БД от старого бинарника.
    fn migrate_schema(&self, conn: &rusqlite::Connection) -> anyhow::Result<()> {
        crate::schema::migrate_extensions(conn)
    }

    fn migrate_repo_index(
        &self,
        repo_root: &Path,
        conn: &rusqlite::Connection,
    ) -> anyhow::Result<()> {
        self.migrate_schema(conn)?;
        crate::index_extras::repair_partial_dcs_schemas(repo_root, conn)?;
        crate::index_extras::upgrade_module_receivers(conn)
    }

    /// MCP-tools, специфичные для конфигураций 1С. Регистрируются в
    /// MCP `tools/list` только если хотя бы у одного репо
    /// `language = "bsl"` (conditional registration этапа 1.5).
    fn additional_tools(&self) -> Vec<Arc<dyn IndexTool>> {
        vec![
            Arc::new(crate::tools::GetObjectStructureTool),
            // Структурный слой (ступень B): контекст вызовов и скелет кода.
            // Хранимого артефакта нет — модуль разбирается на месте, см.
            // `crate::tools::structure`.
            Arc::new(crate::tools::QueryCallSitesTool),
            Arc::new(crate::tools::GetNodeStructureTool),
            Arc::new(crate::tools::GetLineContextTool),
            Arc::new(crate::tools::GetFormHandlersTool),
            Arc::new(crate::tools::GetEventSubscriptionsTool),
            Arc::new(crate::tools::FindPathBslTool),
            // Граф связей данных (этап 1): окрестность объекта и путь между
            // объектами по ссылочным реквизитам/измерениям (data_links).
            Arc::new(crate::tools::GetDataLinksTool),
            Arc::new(crate::tools::FindDataPathTool),
            // Регистраторы регистра / движения документа (recorder-рёбра
            // data_links): «кто пишет в регистр» и «куда пишет документ».
            Arc::new(crate::tools::GetRegisterWritersTool),
            // get_role_rights — права ролей на объект и состав прав роли
            // (таблица role_rights). Именованный tool вместо произвольного SQL:
            // по замеру 28.08.2026 модель к bsl_sql за правами не шла и листала
            // файлы Rights.xml, а именованные инструменты берёт уверенно.
            Arc::new(crate::tools::GetRoleRightsTool),
            // search_terms — поиск по обогащённым termам (этап 5a).
            // Регистрируется всегда, даже без feature `enrichment`:
            // tool сам по себе read-only, не требует HTTP-клиента.
            // Если таблица пуста — просто вернёт {"results": []}.
            Arc::new(crate::tools::SearchTermsTool),
            // bsl_sql — произвольный read-only SELECT по index.db репо
            // («инструмент инструментов»: длинный хвост запросов по
            // метаданным/графам без отдельного named-tool). Guard:
            // только SELECT/WITH + Statement::readonly() + row-cap + таймаут.
            Arc::new(crate::tools::BslSqlTool),
            // get_object_profile — полный паспорт объекта за 1 вызов
            // (структура + формы + модули + связи данных). Горячий агрегат
            // вместо серии get_object_structure/get_form_handlers/get_data_links.
            Arc::new(crate::tools::GetObjectProfileTool),
            // find_references — «карта влияния»: всё, что ссылается на объект,
            // одним вызовом (реверс data_links + metadata_code_usages +
            // role_rights), включая ссылки на члены объекта.
            Arc::new(crate::tools::FindReferencesTool),
            // get_dcs_schema — макет «Схема компоновки данных» за 1 вызов:
            // наборы данных с полями, текст запроса, связи наборов, параметры
            // и варианты настроек (таблицы dcs_schemas / dcs_datasets). Вместо
            // чтения Template.xml по кускам и пересказа его вручную.
            Arc::new(crate::tools::GetDcsSchemaTool),
            // posting_map — карта механизма проведения документа: декларативный
            // состав движений (recorder-рёбра `data_links`), код, достижимый от
            // обработчика проведения по графу вызовов, ФАКТИЧЕСКИЕ записи
            // движений (вызовы `Движения.<Регистр>.Добавить`/`.Записать` из
            // таблицы `calls`) и упоминания регистров в коде. Отвечает на вопрос
            // «где формируются движения этого документа», на который
            // get_register_writers (только декларация) и find_references (плоский
            // список обращений без процедур и без различения чтения и записи) не
            // отвечают.
            Arc::new(crate::tools::PostingMapTool),
        ]
    }

    /// Дополнительная индексация специфичных таблиц 1С после основного
    /// прохода (этап 4c). Парсит Configuration.xml/Forms/EventSubscriptions
    /// и заполняет `metadata_objects`/`metadata_forms`/`event_subscriptions`.
    /// Реализация в [`crate::index_extras::run_index_extras`].
    fn index_extras(
        &self,
        repo_root: &std::path::Path,
        storage: &mut Storage,
    ) -> anyhow::Result<()> {
        crate::index_extras::run_index_extras(repo_root, storage)
    }

    /// Сборщик extras для параллельного парсинга (полный путь индексации).
    /// Вытаскивает BSL-сырьё (обращения к объектам МД и т.д.) из горячих в RAM
    /// parse_results вместо повторного чтения диска в `index_extras`.
    /// Реализация — [`crate::parse_collector::BslParseCollector`].
    fn parse_collector(&self) -> Option<Box<dyn ParseExtrasCollector>> {
        Some(Box::new(crate::parse_collector::BslParseCollector::new()))
    }

    /// Инкрементальное обновление extras для файлов одного watcher-батча.
    /// Slice-rebuild затронутых слоёв графа вызовов + per-object/per-file
    /// апдейт XML-слоёв. Реализация в
    /// [`crate::index_extras::run_incremental_extras`].
    fn index_extras_for_files(
        &self,
        repo_root: &std::path::Path,
        storage: &mut Storage,
        changed: &[PathBuf],
        deleted: &[PathBuf],
    ) -> anyhow::Result<()> {
        crate::index_extras::run_incremental_extras(repo_root, storage, changed, deleted)
    }

    /// Extras считаются наполненными, когда непусты ОБЕ ключевые таблицы,
    /// которые гарантированно есть у нормального BSL-репо: `metadata_objects`
    /// (из Configuration.xml) и слова процедур в `procedure_enrichment`
    /// (из .bsl). Подпись слов не важна: после `enrich` посчитанных при индексации
    /// (`mech:%`) может не остаться вовсе. Любая отсутствует/пуста (старая
    /// схема, прерванный прогон) → `false` → демон сделает полный `index_extras`. Прочие extras
    /// (event_subscriptions/forms) не проверяем — они легитимно бывают пусты.
    fn changed_side_files(&self, repo_root: &Path, storage: &Storage) -> Vec<PathBuf> {
        crate::index_extras::changed_dump_infos(repo_root, storage.conn()).unwrap_or_else(|e| {
            tracing::warn!("описи выгрузки не сверены: {e:#}");
            Vec::new()
        })
    }

    fn addressed_callers(
        &self,
        storage: &Storage,
        name: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        crate::qualified_callers::addressed_callers(storage, name)
    }

    /// Опись выгрузки в индекс файлов не входит, но задаёт версии модулей.
    fn reads_unindexed_file(&self, path: &std::path::Path) -> bool {
        path.file_name().and_then(|s| s.to_str()) == Some("ConfigDumpInfo.xml")
    }

    fn extras_present(&self, storage: &Storage) -> bool {
        let conn = storage.conn();
        let meta: i64 = conn
            .query_row("SELECT COUNT(*) FROM metadata_objects", [], |r| r.get(0))
            .unwrap_or(0);
        if meta == 0 {
            return false;
        }
        let terms: i64 = conn
            .query_row("SELECT COUNT(*) FROM procedure_enrichment", [], |r| {
                r.get(0)
            })
            .unwrap_or(0);
        terms > 0
    }

    /// Слова процедур тоже считаются: после удаления `Configuration.xml` объектов
    /// нет, а слова и граф оставшегося кода нужно обновлять и дальше.
    fn has_extras_data(&self, storage: &Storage) -> bool {
        ["metadata_objects", "procedure_enrichment"]
            .iter()
            .any(|table| {
                let sql = format!("SELECT EXISTS(SELECT 1 FROM {table})");
                storage
                    .conn()
                    .query_row(&sql, [], |r| r.get(0))
                    .unwrap_or(false)
            })
    }

    /// Декларативные привязки процедуры — то, что зовёт её не код, а платформа:
    /// обработчик события формы (по записи в описании формы), обработчик
    /// подписки на событие (по строке подписки) и перехват расширением. Рёбер в
    /// графе вызовов кода у таких привязок нет и быть не может. Без этого
    /// `get_callers` по обработчику подписки отвечал «0 рёбер», и это читалось
    /// как «процедура нигде не используется».
    fn add_event_xml(&self, storage: &Storage, bindings: &mut [serde_json::Value]) {
        let paths: std::collections::BTreeSet<_> = bindings
            .iter()
            .filter(|h| h["kind"] == "form_binding" && h["binding"] == "event")
            .filter_map(|h| h["path"].as_str().map(String::from))
            .collect();
        if !paths.is_empty() {
            crate::tools::add_form_events(
                storage,
                bindings,
                &paths.into_iter().collect::<Vec<_>>(),
            );
        }
    }

    fn declarative_callers(
        &self,
        storage: &Storage,
        function_name: &str,
    ) -> Vec<serde_json::Value> {
        crate::declarative_bindings::declarative_bindings(storage, function_name)
    }

    fn function_overrides(
        &self,
        storage: &Storage,
        name: &str,
        path: &str,
    ) -> Vec<serde_json::Value> {
        crate::declarative_bindings::function_overrides(storage, name, path)
    }

    fn indexed_entry_points(
        &self,
        storage: &Storage,
        path: &str,
        name: &str,
    ) -> Vec<serde_json::Value> {
        let mut points = crate::declarative_bindings::scheduled_job_bindings(storage, path, name);
        points.extend(crate::declarative_bindings::service_bindings(
            storage, path, name,
        ));
        points
    }

    fn resolved_callers(
        &self,
        storage: &Storage,
        name: &str,
        accept_path: &dyn Fn(&str) -> bool,
    ) -> anyhow::Result<Vec<CallRecord>> {
        crate::qualified_callers::resolved_callers(storage, name, accept_path)
    }

    fn indirect_call_hint(&self, storage: &Storage, name: &str) -> Option<String> {
        crate::qualified_callers::literal_hint(storage, name)
    }

    /// Вызовы с квалификатором: `ОбщийМодуль.Метод`, `Справочники.X.Метод` и
    /// `Переменная.Метод` из формы, привязанный графом к модулю объекта.
    fn qualified_callers(&self, storage: &Storage, function_name: &str) -> Vec<CallRecord> {
        crate::qualified_callers::qualified_callers(storage, function_name)
    }

    fn callers_of_definition(&self, storage: &Storage, name: &str, path: &str) -> Vec<CallRecord> {
        crate::qualified_callers::callers_of_definition(storage, name, path)
    }

    fn bindings_of_definition(
        &self,
        storage: &Storage,
        name: &str,
        path: &str,
    ) -> Vec<serde_json::Value> {
        crate::declarative_bindings::bindings_of_definition(storage, name, path)
    }

    /// Все вызовы процедуры, которым граф проставил адрес определения
    /// (`ОбработкаОбъект.Метод` из формы): вызов как записан →
    /// `(путь файла, имя процедуры)`.
    fn bound_callees(
        &self,
        storage: &Storage,
        caller_path: &str,
        caller: &str,
    ) -> HashMap<String, (String, String)> {
        crate::qualified_callers::bound_callees(storage, caller_path, caller)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn name_is_bsl() {
        assert_eq!(BslLanguageProcessor::new().name(), "bsl");
    }

    #[test]
    fn parser_returns_bsl_language_parser() {
        let p = BslLanguageProcessor::new();
        let parser = p.parser().expect("BSL процессор должен иметь парсер");
        assert_eq!(parser.language_name(), "bsl");
        assert!(parser.file_extensions().contains(&"bsl"));
    }

    #[test]
    fn detects_configuration_xml() {
        let tmp = TempDir::new().unwrap();
        let p = BslLanguageProcessor::new();

        // Без маркера — не наш репо.
        assert!(!p.detects(tmp.path()));

        // С Configuration.xml — наш.
        std::fs::File::create(tmp.path().join("Configuration.xml")).unwrap();
        assert!(p.detects(tmp.path()));
    }

    #[test]
    fn detects_multi_config_layout() {
        // Реалистичная структура git-репо 1С:
        //   MyRepo/base/Configuration.xml
        //   MyRepo/extensions/EF_X/Configuration.xml
        //   MyRepo/external/...
        // — Configuration.xml в корне НЕТ, но рекурсивный поиск находит
        // вложенные. detects() должен вернуть true.
        let tmp = TempDir::new().unwrap();
        let p = BslLanguageProcessor::new();
        assert!(!p.detects(tmp.path()), "пустой репо — не наш");

        let base = tmp.path().join("base");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::File::create(base.join("Configuration.xml")).unwrap();
        assert!(p.detects(tmp.path()), "base/Configuration.xml — наш");

        // Дополним репо расширением — поведение остаётся true.
        let ext = tmp.path().join("extensions").join("EF_X");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::File::create(ext.join("Configuration.xml")).unwrap();
        assert!(p.detects(tmp.path()), "base + extensions — всё ещё наш");
    }

    #[test]
    fn detects_edt_workspace() {
        // Выгрузка 1C:EDT: Configuration.xml нет вообще, признак формата —
        // src/Configuration/Configuration.mdo.
        let tmp = TempDir::new().unwrap();
        let p = BslLanguageProcessor::new();
        assert!(!p.detects(tmp.path()), "пустой репо — не наш");

        let cfg = tmp.path().join("src").join("Configuration");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::File::create(cfg.join("Configuration.mdo")).unwrap();
        assert!(
            p.detects(tmp.path()),
            "src/Configuration/Configuration.mdo — наш"
        );
    }

    #[test]
    fn detects_does_not_recurse_too_deep() {
        // Ограничение глубины: Configuration.xml на 4-м уровне (root/a/b/c/Cfg.xml)
        // не должен срабатывать как маркер — это защита от случайных
        // тестовых fixtures глубоко в дереве.
        let tmp = TempDir::new().unwrap();
        let deep = tmp.path().join("a").join("b").join("c");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::File::create(deep.join("Configuration.xml")).unwrap();
        let p = BslLanguageProcessor::new();
        assert!(
            !p.detects(tmp.path()),
            "слишком глубоко — не должны срабатывать"
        );
    }

    #[test]
    fn schema_extensions_include_bsl_specific_tables() {
        // На этапе 3 у BslLanguageProcessor появились DDL-расширения:
        // metadata_objects, metadata_forms, event_subscriptions.
        // Сами tools пока пусты — они придут на этапе 6.
        let p = BslLanguageProcessor::new();
        let exts = p.schema_extensions();
        assert!(!exts.is_empty(), "schema_extensions не должен быть пуст");
        let joined = exts.concat();
        assert!(joined.contains("metadata_objects"));
        assert!(joined.contains("metadata_forms"));
        assert!(joined.contains("event_subscriptions"));
    }

    #[test]
    fn additional_tools_registered() {
        // 15 1С-tool'ов: 4 от метаданных + search_terms + 2 графа связей данных
        // + get_register_writers (регистраторы/движения) + get_role_rights
        // (права ролей) + bsl_sql (произвольный read-only SELECT)
        // + get_object_profile (паспорт объекта за 1 вызов)
        // + find_references (карта влияния: реверс data_links + код + права)
        // + get_dcs_schema (макет СКД: наборы, поля, текст запроса, варианты)
        // + posting_map (карта механизма проведения: записи движений по регистрам).
        let p = BslLanguageProcessor::new();
        let tools = p.additional_tools();
        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert!(names.contains(&"get_object_structure"));
        assert!(names.contains(&"get_form_handlers"));
        assert!(names.contains(&"get_event_subscriptions"));
        assert!(names.contains(&"find_path_bsl"));
        assert!(names.contains(&"search_terms"));
        assert!(names.contains(&"get_data_links"));
        assert!(names.contains(&"find_data_path"));
        assert!(names.contains(&"get_register_writers"));
        assert!(names.contains(&"get_role_rights"));
        assert!(names.contains(&"bsl_sql"));
        assert!(names.contains(&"get_object_profile"));
        assert!(names.contains(&"find_references"));
        assert!(names.contains(&"get_dcs_schema"));
        assert!(names.contains(&"posting_map"));
        assert!(names.contains(&"query_call_sites"));
        assert!(names.contains(&"get_node_structure"));
        assert!(names.contains(&"get_line_context"));
        assert_eq!(tools.len(), 17);
    }

    /// Профиль `compact`: у операции есть группа, строка каталога и пример,
    /// в котором заданы все обязательные параметры и нет лишних.
    #[test]
    fn tools_have_catalog_entries() {
        for tool in BslLanguageProcessor::new().additional_tools() {
            let name = tool.name();
            let entry = tool
                .catalog_entry()
                .unwrap_or_else(|| panic!("{name}: нет catalog_entry"));
            assert!(["metadata", "calls", "search", "code"].contains(&entry.group));
            assert!(!entry.summary.is_empty());
            let schema = tool.input_schema();
            let example = entry.example.as_object().unwrap();
            for key in example.keys() {
                assert!(schema["properties"].get(key).is_some(), "{name}: {key}");
            }
            for key in schema["required"].as_array().unwrap() {
                let key = key.as_str().unwrap();
                assert!(key == "repo" || example.contains_key(key), "{name}: {key}");
            }
        }
    }

    #[test]
    fn all_tools_are_bsl_specific() {
        // Каждый tool должен заявлять applicable_languages = ["bsl"]
        let p = BslLanguageProcessor::new();
        for tool in p.additional_tools() {
            let langs = tool.applicable_languages();
            assert_eq!(
                langs,
                Some(&["bsl"][..]),
                "tool '{}' должен быть привязан к bsl, а не к {:?}",
                tool.name(),
                langs
            );
        }
    }
}
