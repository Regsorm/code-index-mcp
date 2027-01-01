// Интеграционные тесты для 1С MCP-tools (этап 6).
//
// Каждый тест:
//  1. Создаёт временную SQLite-БД с базовой схемой core +
//     bsl-extension schema_extensions.
//  2. Заполняет таблицы тестовыми данными (вручную или через
//     run_index_extras).
//  3. Вызывает соответствующий IndexTool::execute и проверяет
//     результат.
//
// Тесты в `tests/` потому что нужен полный API code-index-core
// (Storage, ToolContext) — внутри `bsl-extension` тяжело собрать
// все эти типы из-за приватных полей и Mutex<Storage>.

use std::sync::Arc;

use bsl_extension::{
    schema::SCHEMA_EXTENSIONS,
    tools::{
        BslSqlTool, FindDataPathTool, FindPathBslTool, FindReferencesTool, GetDataLinksTool,
        GetDcsSchemaTool, GetEventSubscriptionsTool, GetFormHandlersTool, GetObjectProfileTool,
        GetObjectStructureTool, GetRegisterWritersTool, GetRoleRightsTool, PostingMapTool,
        QueryCallSitesTool, SearchTermsTool,
    },
};
use code_index_core::extension::{IndexTool, ToolContext};
use code_index_core::storage::{Storage, StoragePool};
use rusqlite::params;
use serde_json::Value;
use tempfile::TempDir;

const REPO: &str = "default";

fn fresh_storage() -> (TempDir, Arc<StoragePool>) {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("test.db");
    let storage = Storage::open_file(&db_path).unwrap();
    storage.apply_schema_extensions(SCHEMA_EXTENSIONS).unwrap();
    (tmp, StoragePool::single(storage))
}

/// Запустить tool и вернуть **распакованное** значение `result` из ответа.
///
/// С 0.9.0 все extension-tools возвращают `{result, _meta: {dependent_files: [...]}}`
/// для event-based cache invalidation. Тесты проверяют поле `_meta` отдельно
/// (must exist и быть массивом), а основной result отдают наружу как раньше —
/// чтобы сохранить совместимость существующих assert'ов по `res["..."]`.
async fn run_tool(tool: &dyn IndexTool, storage: &Arc<StoragePool>, args: Value) -> Value {
    let ctx = ToolContext {
        repo: REPO,
        root_path: None,
        language: Some("bsl"),
        storage,
    };
    let raw = tool.execute(args, ctx).await;
    assert!(
        raw["_meta"]["dependent_files"].is_array(),
        "tool обязан возвращать _meta.dependent_files (массив, возможно пустой). Получили: {raw}"
    );
    raw["result"].clone()
}

#[tokio::test]
async fn lookup_hints_distinguish_empty_index_from_empty_results() {
    use code_index_core::mcp::tools::HINT_EMPTY_INDEX;
    use code_index_core::storage::models::FileRecord;
    use serde_json::json;

    let storage = Storage::open_in_memory().unwrap();
    storage.apply_schema_extensions(SCHEMA_EXTENSIONS).unwrap();
    let pool = StoragePool::single(storage);
    let cases: [(&dyn IndexTool, Value); 8] = [
        (
            &GetObjectStructureTool,
            json!({"full_name": "Document.Missing"}),
        ),
        (
            &GetObjectStructureTool,
            json!({"full_names": ["Document.Missing"]}),
        ),
        (&GetObjectStructureTool, json!({"name_like": "Missing"})),
        (
            &GetObjectProfileTool,
            json!({"full_name": "Document.Missing"}),
        ),
        (&GetRoleRightsTool, json!({"role": "Missing"})),
        (&GetRoleRightsTool, json!({"object": "Document.Missing"})),
        (
            &GetEventSubscriptionsTool,
            json!({"handler_module": "Missing"}),
        ),
        (&SearchTermsTool, json!({"query": "Missing"})),
    ];
    for is_empty in [true, false] {
        if !is_empty {
            pool.get()
                .await
                .unwrap()
                .upsert_file(&FileRecord {
                    id: None,
                    path: "Module.bsl".into(),
                    content_hash: "test".into(),
                    language: "bsl".into(),
                    lines_total: 1,
                    indexed_at: "2026-12-01".into(),
                    mtime: None,
                    file_size: Some(1),
                })
                .unwrap();
        }
        for (tool, args) in &cases {
            let response = run_tool(*tool, &pool, args.clone()).await;
            let value = if args.get("full_names").is_some() {
                &response["results"][0]
            } else {
                &response
            };
            assert_eq!(
                value["hint"] == HINT_EMPTY_INDEX,
                is_empty,
                "{}: {response}",
                tool.name()
            );
            if tool.name() == "search_terms" {
                assert_eq!(
                    value["hint"].as_str().unwrap().contains("--force"),
                    !is_empty
                );
            }
        }
    }
}

// ── get_dcs_schema ────────────────────────────────────────────────────────

/// Схема компоновки: одна строка `dcs_schemas`, один набор и одно ребро
/// `dcs_query` на прочитанный объект.
async fn seed_dcs(storage: &Arc<StoragePool>) {
    let s = storage.get().await.unwrap();
    let conn = s.conn();
    conn.execute(
        "INSERT INTO dcs_schemas (repo, template_full_name, owner_full_name, title, content_file, \
         links_json, calculated_fields_json, totals_json, parameters_json, variants_json, \
         templates_count, data_sets_count, fields_count, links_count, calculated_fields_count, \
         totals_count, parameters_count, variants_count) \
         VALUES ('default', 'Report.Отчет.Template.Схема', 'Report.Отчет', 'Схема', \
         'Reports/Отчет/Templates/Схема/Ext/Template.xml', '[]', '[]', '[]', \
         '[{\"name\":\"Параметр1\"}]', '[]', 0, 1, 1, 0, 0, 0, 1, 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO dcs_datasets (repo, template_full_name, data_set_name, kind, data_source, \
         object_name, query_text, fields_json, parent_set) \
         VALUES ('default', 'Report.Отчет.Template.Схема', 'Набор1', 'query', 'ИсточникДанных1', \
         NULL, 'ВЫБРАТЬ Контрагент ИЗ Справочник.Контрагенты', '[{\"name\":\"Контрагент\"}]', '')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO data_links (repo, from_object, from_path, to_object, link_kind, is_composite, \
         is_universal, to_object_key) \
         VALUES ('default', 'Report.Отчет', 'Схема.Набор1', 'Catalog.Контрагенты', 'dcs_query', \
         0, 0, 'catalog.контрагенты')",
        [],
    )
    .unwrap();
    // `reads` отдаёт объекты из перечня метаданных (#127).
    conn.execute(
        "INSERT INTO metadata_objects (repo, full_name, meta_type, name) \
         VALUES ('default', 'Catalog.Контрагенты', 'Catalog', 'Контрагенты')",
        [],
    )
    .unwrap();
    bsl_extension::schema::backfill_metadata_object_keys(conn).unwrap();
}

#[tokio::test]
async fn get_dcs_schema_by_template_and_owner() {
    let (_tmp, storage) = fresh_storage();
    seed_dcs(&storage).await;

    // По имени макета.
    let res = run_tool(
        &GetDcsSchemaTool,
        &storage,
        serde_json::json!({"repo": REPO, "full_name": "Report.Отчет.Template.Схема"}),
    )
    .await;
    // Форма ответа одна и по макету, и по владельцу: список схем + их число.
    assert_eq!(res["schemas_count"].as_u64(), Some(1));
    let s = &res["schemas"][0];
    assert_eq!(s["owner"].as_str(), Some("Report.Отчет"));
    assert_eq!(
        s["template_full_name"].as_str(),
        Some("Report.Отчет.Template.Схема")
    );
    assert_eq!(s["data_sets"][0]["name"].as_str(), Some("Набор1"));
    assert!(s["data_sets"][0]["query"]
        .as_str()
        .unwrap_or_default()
        .contains("Справочник.Контрагенты"));
    assert!(s["data_sets"][0]["fields"].is_array());
    assert_eq!(s["reads"][0].as_str(), Some("Catalog.Контрагенты"));

    // По имени владельца (синоним ключа object).
    let res = run_tool(
        &GetDcsSchemaTool,
        &storage,
        serde_json::json!({"repo": REPO, "object": "Report.Отчет"}),
    )
    .await;
    assert_eq!(res["requested"].as_str(), Some("Report.Отчет"));
    assert_eq!(
        res["schemas"][0]["template_full_name"].as_str(),
        Some("Report.Отчет.Template.Схема")
    );

    // include_query=false → только длина запроса.
    let res = run_tool(
        &GetDcsSchemaTool,
        &storage,
        serde_json::json!({"repo": REPO, "template": "Report.Отчет.Template.Схема", "include_query": false}),
    )
    .await;
    let s = &res["schemas"][0];
    assert!(s["data_sets"][0]["query"].is_null());
    assert!(s["data_sets"][0]["query_length"].as_u64().unwrap_or(0) > 0);

    // sections=['parameters'] → наборов нет, параметры есть.
    let res = run_tool(
        &GetDcsSchemaTool,
        &storage,
        serde_json::json!({"repo": REPO, "name": "Report.Отчет.Template.Схема", "sections": ["parameters"]}),
    )
    .await;
    let s = &res["schemas"][0];
    assert!(s.get("data_sets").is_none());
    assert!(s["parameters"].is_array());
    // Опознание и счётчики остаются при любой выборке секций.
    assert!(s["data_sets_count"].is_number());
    assert_eq!(
        s["template_full_name"].as_str(),
        Some("Report.Отчет.Template.Схема")
    );

    // sections=['data_sets'] без 'fields' → наборы без полей, с их числом.
    let res = run_tool(
        &GetDcsSchemaTool,
        &storage,
        serde_json::json!({"repo": REPO, "full_name": "Report.Отчет.Template.Схема", "sections": ["data_sets"]}),
    )
    .await;
    let s = &res["schemas"][0];
    assert!(s["data_sets"][0].get("fields").is_none());
    assert!(s["data_sets"][0]["fields_count"].is_number());

    // «Не найдено» — ошибка и подсказка.
    let res = run_tool(
        &GetDcsSchemaTool,
        &storage,
        serde_json::json!({"repo": REPO, "full_name": "НичегоТакого"}),
    )
    .await;
    assert!(res["error"].is_string());
    assert!(res["hint"].is_string());
}

/// Формы и схемы внешнего отчёта отвечают и по имени `Report.X`, под которым лежали до
/// 1.28.0. У обработок с общим именем ответ перечисляет точные имена.
#[tokio::test]
async fn external_objects_answer_to_their_former_names() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        let conn = s.conn();
        for (name, kind) in [
            ("ExternalReport.Отчет", "ExternalReport"),
            ("ExternalReport.Отчет.Template.Схема", "Template"),
            (
                "ExternalDataProcessor.Чистка (epf/1)",
                "ExternalDataProcessor",
            ),
            (
                "ExternalDataProcessor.Чистка (epf/2)",
                "ExternalDataProcessor",
            ),
        ] {
            conn.execute(
                "INSERT INTO metadata_objects (repo, full_name, meta_type, name) \
                 VALUES ('default', ?1, ?2, 'x')",
                params![name, kind],
            )
            .unwrap();
        }
        bsl_extension::schema::backfill_metadata_object_keys(conn).unwrap();
        // Вторая обработка полнее, но форма `Старая` есть только у первой.
        for (owner, form, path) in [
            ("ExternalReports.Отчет", "Форма", "Отчет.xml"),
            (
                "ExternalDataProcessors.Чистка (epf/1)",
                "Старая",
                "epf/1.xml",
            ),
            (
                "ExternalDataProcessors.Чистка (epf/1)",
                "Форма",
                "epf/1.xml",
            ),
            (
                "ExternalDataProcessors.Чистка (epf/2)",
                "Форма",
                "epf/2.xml",
            ),
            (
                "ExternalDataProcessors.Чистка (epf/2)",
                "Список",
                "epf/2.xml",
            ),
            (
                "ExternalDataProcessors.Чистка (epf/2)",
                "Выбор",
                "epf/2.xml",
            ),
        ] {
            conn.execute(
                "INSERT INTO metadata_forms \
                 (repo, owner_full_name, form_name, handlers_json, source_paths_json) \
                 VALUES ('default', ?1, ?2, '[{\"event\":\"ПриОткрытии\",\"handler\":\"О\"}]', ?3)",
                params![owner, form, serde_json::json!([path]).to_string()],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO dcs_schemas (repo, template_full_name, owner_full_name, title, \
             content_file, links_json, calculated_fields_json, totals_json, parameters_json, \
             variants_json, templates_count, data_sets_count, fields_count, links_count, \
             calculated_fields_count, totals_count, parameters_count, variants_count) \
             VALUES ('default', 'ExternalReport.Отчет.Template.Схема', 'ExternalReport.Отчет', \
             'Схема', 'x.xml', '[]', '[]', '[]', '[]', '[]', 0, 0, 0, 0, 0, 0, 0, 0)",
            [],
        )
        .unwrap();
    }
    seed_links(
        &storage,
        &[(
            "ExternalReport.Отчет".to_string(),
            "Схема.Набор1".to_string(),
            "Catalog.Товары".to_string(),
        )],
    )
    .await;
    let forms = |args: Value| run_tool(&GetFormHandlersTool, &storage, args);
    for owner in ["Reports.Отчет", "Report.отчет", "ExternalReport.Отчет"] {
        for args in [
            serde_json::json!({"repo": REPO, "owner_full_name": owner}),
            serde_json::json!({"repo": REPO, "owner_full_name": owner, "form_name": "Форма"}),
        ] {
            let res = forms(args).await;
            assert_eq!(
                res["canonical_owner_full_name"], "ExternalReport.Отчет",
                "{owner}: {res}"
            );
        }
    }
    for name in ["Report.Отчет", "Report.Отчет.Template.Схема"] {
        let args = serde_json::json!({"repo": REPO, "full_name": name});
        let res = run_tool(&GetDcsSchemaTool, &storage, args).await;
        assert_eq!(
            res["schemas"][0]["template_full_name"], "ExternalReport.Отчет.Template.Схема",
            "{name}: {res}"
        );
    }
    // Имя у двух: отвечает самая полная, недостающая форма берётся у другой.
    let both = serde_json::json!([
        "ExternalDataProcessor.Чистка (epf/2)",
        "ExternalDataProcessor.Чистка (epf/1)"
    ]);
    let res =
        forms(serde_json::json!({"repo": REPO, "owner_full_name": "DataProcessor.Чистка"})).await;
    assert_eq!(res["namesakes"], both, "{res}");
    assert_eq!(res["canonical_owner_full_name"], both[0], "{res}");
    assert_eq!(res["forms_total"], 4, "{res}");
    let form = res["forms"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["form_name"] == "Форма")
        .unwrap();
    let paths = form["handlers"].as_array().unwrap().iter();
    let paths: Vec<_> = paths.map(|h| h["source_path"].as_str().unwrap()).collect();
    assert_eq!(
        (&form["form_name"], paths),
        (&serde_json::json!("Форма"), vec!["epf/2.xml", "epf/1.xml"])
    );
    let args = serde_json::json!({"repo": REPO, "owner_full_name": "DataProcessors.Чистка", "form_name": "Старая"});
    assert_eq!(forms(args).await["canonical_owner_full_name"], both[1]);
    let args = serde_json::json!({"repo": REPO, "full_name": "DataProcessor.Чистка"});
    let res = run_tool(&GetObjectProfileTool, &storage, args).await;
    assert_eq!(
        (&res["forms_total"], &res["forms_handlers_total"]),
        (&serde_json::json!(4), &serde_json::json!(5)),
        "{res}"
    );
    let exact = serde_json::json!({"repo": REPO, "owner_full_name": both[1]});
    let res = forms(exact).await;
    assert_eq!(res["forms_total"], 2);
    assert!(res["namesakes"].is_null(), "{res}");
    seed_links(
        &storage,
        &[
            (
                both[0].as_str().unwrap().into(),
                "С.Н".into(),
                "Catalog.Общий".into(),
            ),
            (
                both[1].as_str().unwrap().into(),
                "С.Н".into(),
                "Catalog.Старый".into(),
            ),
        ],
    )
    .await;
    let args =
        serde_json::json!({"repo": REPO, "object": "DataProcessor.Чистка", "direction": "out"});
    let res = run_tool(&GetDataLinksTool, &storage, args).await;
    assert_eq!(res["out"].as_array().map(Vec::len), Some(2), "{res}");
    let args =
        serde_json::json!({"repo": REPO, "from": "DataProcessor.Чистка", "to": "Catalog.Старый"});
    let res = run_tool(&FindDataPathTool, &storage, args).await;
    assert_eq!(
        (&res["found"], &res["from"]),
        (&serde_json::json!(true), &both[1]),
        "{res}"
    );

    let args = serde_json::json!({"repo": REPO, "object": "Report.Отчет", "direction": "out"});
    let res = run_tool(&GetDataLinksTool, &storage, args).await;
    assert!(res.to_string().contains("Catalog.Товары"), "{res}");
    let args = serde_json::json!({"repo": REPO, "from": "Report.Отчет", "to": "Catalog.Товары"});
    let res = run_tool(&FindDataPathTool, &storage, args).await;
    assert_eq!(res["found"], true, "{res}");

    // Запрос SQL с прежним именем находит те же строки, замена видна в ответе.
    let sql = |text: &str, params: Value| {
        let args = serde_json::json!({"repo": REPO, "sql": text, "params": params});
        run_tool(&BslSqlTool, &storage, args)
    };
    for (text, params) in [
        (
            "SELECT form_name FROM metadata_forms WHERE owner_full_name = 'Reports.Отчет'",
            vec![],
        ),
        (
            "SELECT form_name FROM metadata_forms WHERE owner_full_name = ?1",
            vec!["Reports.Отчет"],
        ),
        (
            "SELECT title FROM dcs_schemas WHERE template_full_name LIKE 'Report.Отчет.Template.%'",
            vec![],
        ),
        (
            "SELECT to_object FROM data_links WHERE from_object = 'Отчет.Отчет'",
            vec![],
        ),
    ] {
        let res = sql(text, serde_json::json!(params)).await;
        assert_eq!(res["row_count"], 1, "{text}: {res}");
        assert!(
            res["normalized_literals"].to_string().contains("External"),
            "{res}"
        );
    }
    for (text, params) in [
        ("SELECT form_name FROM metadata_forms WHERE owner_full_name = 'DataProcessors.Чистка'", vec![]),
        ("SELECT form_name FROM metadata_forms WHERE owner_full_name = ?", vec!["DataProcessors.Чистка"]),
        ("SELECT form_name FROM metadata_forms WHERE owner_full_name LIKE 'DataProcessors.Чистка%'", vec![]),
        ("SELECT form_name FROM metadata_forms WHERE owner_full_name IN ('Catalogs.Нет', 'DataProcessors.Чистка')", vec![]),
        ("SELECT form_name FROM metadata_forms WHERE owner_full_name IN (?1)", vec!["DataProcessors.Чистка"]),
    ] {
        let res = sql(text, serde_json::json!(params)).await;
        assert_eq!(res["row_count"], 5, "{text}: {res}");
    }
    let res = sql(
        "SELECT form_name FROM metadata_forms WHERE 'DataProcessors.Чистка' = owner_full_name",
        serde_json::json!([]),
    )
    .await;
    assert_eq!(
        res["did_you_mean"].as_array().map(Vec::len),
        Some(2),
        "{res}"
    );
    // Ключ формы в графе вызовов: прежний ключ находит те же рёбра.
    {
        let s = storage.get().await.unwrap();
        for (caller, callee) in [
            ("form::ExternalReports.Отчет::Форма::Соб", "Отчет.bsl::О"),
            (
                "form::ExternalDataProcessors.Чистка (epf/1)::Форма::Соб",
                "epf/1.bsl::О",
            ),
            (
                "form::ExternalDataProcessors.Чистка (epf/2)::Форма::Соб",
                "epf/2.bsl::О",
            ),
        ] {
            s.conn()
                .execute(
                    "INSERT INTO proc_call_graph \
                     (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) \
                     VALUES ('default', ?1, 'О', ?2, 'form_event')",
                    params![caller, callee],
                )
                .unwrap();
        }
    }
    for (from, to) in [
        ("form::Reports.Отчет::Форма::Соб", "Отчет.bsl::О"),
        ("form::DataProcessors.Чистка::Форма::Соб", "epf/1.bsl::О"),
        (
            "form::DataProcessors.Чистка::Форма::Соб::source=epf/2.xml",
            "epf/2.bsl::О",
        ),
    ] {
        let args = serde_json::json!({"repo": REPO, "from": from, "to": to});
        let res = run_tool(&FindPathBslTool, &storage, args).await;
        assert_eq!(res["found"], true, "{from}: {res}");
    }
    for (text, count) in [
        ("SELECT 1 FROM proc_call_graph WHERE caller_proc_key = 'form::Reports.Отчет::Форма::Соб'", 1),
        ("SELECT 1 FROM proc_call_graph WHERE caller_proc_key LIKE 'form::DataProcessors.Чистка::%'", 2),
    ] {
        let res = sql(text, serde_json::json!([])).await;
        assert_eq!(res["row_count"], count, "{text}: {res}");
    }
    // Ссылки из кода хранятся под именем из кода: такой запрос не переписывается.
    let res = sql(
        "SELECT file_path FROM metadata_code_usages WHERE object_ref = 'Report.Отчет'",
        serde_json::json!([]),
    )
    .await;
    assert!(res["normalized_literals"].is_null(), "{res}");
}

#[tokio::test]
async fn get_dcs_schema_truncates_under_budget() {
    let (_tmp, storage) = fresh_storage();
    seed_dcs(&storage).await;

    let res = run_tool(
        &GetDcsSchemaTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "full_name": "Report.Отчет.Template.Схема",
            "max_response_bytes": 200
        }),
    )
    .await;
    // Текст запроса ушёл первым, но его длина и признак усечения на месте.
    let s = &res["schemas"][0];
    assert!(s["data_sets"][0]["query_length"].is_number());
    assert_eq!(s["data_sets"][0]["query_truncated"].as_bool(), Some(true));
    // Опознание и счётчики не урезаются никогда.
    assert_eq!(
        s["template_full_name"].as_str(),
        Some("Report.Отчет.Template.Схема")
    );
    assert!(s["content_file"].is_string());
    assert!(s["parameters_count"].is_number());
    // Подсказка называет ручку повтора.
    assert!(res["hint"]
        .as_str()
        .unwrap_or_default()
        .contains("max_response_bytes="));
}

// ── get_object_structure ──────────────────────────────────────────────────

#[tokio::test]
async fn get_object_structure_returns_existing() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO metadata_objects (repo, full_name, meta_type, name, synonym) \
                 VALUES (?, ?, ?, ?, ?)",
                params![
                    REPO,
                    "Catalog.Контрагенты",
                    "Catalog",
                    "Контрагенты",
                    "Контрагенты"
                ],
            )
            .unwrap();
    }
    let res = run_tool(
        &GetObjectStructureTool,
        &storage,
        serde_json::json!({"repo": REPO, "full_name": "Catalog.Контрагенты"}),
    )
    .await;
    assert_eq!(res["meta_type"].as_str(), Some("Catalog"));
    assert_eq!(res["name"].as_str(), Some("Контрагенты"));
    assert_eq!(res["synonym"].as_str(), Some("Контрагенты"));
}

// ── Регистр кириллицы в имени объекта (T-3) ───────────────────────────────
//
// Имена объектов 1С кириллические, и регистр в них легко перепутать. SQLite
// кириллицу не сворачивает, поэтому точное сравнение промахивалось МОЛЧА:
// связи отвечали «на объект никто не ссылается», регистраторы — «регистраторов
// нет». Ответ выглядел содержательным выводом об объекте — это опаснее ошибки.

/// Перечень объектов + связи для проверок регистра.
async fn seed_case_fixture(storage: &Arc<StoragePool>) {
    let s = storage.get().await.unwrap();
    let conn = s.conn();
    for (fqn, mt, nm) in [
        ("Catalog.Организации", "Catalog", "Организации"),
        (
            "Document.РеализацияТоваров",
            "Document",
            "РеализацияТоваров",
        ),
        (
            "AccumulationRegister.ВыручкаИСебестоимость",
            "AccumulationRegister",
            "ВыручкаИСебестоимость",
        ),
    ] {
        conn.execute(
            "INSERT INTO metadata_objects (repo, full_name, meta_type, name, synonym) \
             VALUES (?, ?, ?, ?, ?)",
            params![REPO, fqn, mt, nm, nm],
        )
        .unwrap();
    }
    bsl_extension::schema::backfill_metadata_object_keys(conn).unwrap();
    for (from, path, to, kind) in [
        (
            "Document.РеализацияТоваров",
            "Организация",
            "Catalog.Организации",
            "attr",
        ),
        (
            "Document.РеализацияТоваров",
            "Движения",
            "AccumulationRegister.ВыручкаИСебестоимость",
            "recorder",
        ),
    ] {
        conn.execute(
            "INSERT INTO data_links \
             (repo, from_object, from_path, to_object, link_kind, to_object_key) \
             VALUES (?, ?, ?, ?, ?, ?)",
            params![REPO, from, path, to, kind, to.to_lowercase()],
        )
        .unwrap();
    }
}

#[tokio::test]
async fn object_structure_found_despite_name_case() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    let res = run_tool(
        &GetObjectStructureTool,
        &storage,
        serde_json::json!({"repo": REPO, "full_name": "Catalog.организации"}),
    )
    .await;
    assert!(
        res["error"].is_null(),
        "имя с иным регистром должно резолвиться, а не давать ошибку: {res}"
    );
    assert_eq!(res["name"].as_str(), Some("Организации"));
}

#[tokio::test]
async fn object_and_form_accept_decomposed_input() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        s.conn().execute(
            "INSERT INTO metadata_objects (repo, full_name, meta_type, name, full_name_key, attributes_json) VALUES ('default', 'Document.ТестовыйДокумент', 'Document', 'ТестовыйДокумент', 'document.тестовыйдокумент', '{}')",
            [],
        ).unwrap();
        s.conn().execute(
            "INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json) VALUES ('default', 'Documents.ТестовыйДокумент', 'ФормаВыбора', '[]')",
            [],
        ).unwrap();
        s.conn().execute(
            "INSERT INTO metadata_modules (repo, full_name, object_name, module_type, object_id, property_id, code_path, extension_name) VALUES ('default', 'Documents.ТестовыйДокумент.ObjectModule', 'Documents.ТестовыйДокумент', 'ObjectModule', 'obj', 'prop', 'Documents/ТестовыйДокумент/Ext/ObjectModule.bsl', '')",
            [],
        ).unwrap();
        s.conn().execute(
            "INSERT INTO data_links (repo, from_object, from_path, to_object, link_kind) VALUES ('default', 'Document.ТестовыйДокумент', '', 'AccumulationRegister.ТестовыйРегистр', 'recorder')",
            [],
        ).unwrap();
    }
    let name = "Document.Тестовыи\u{306}Документ";
    let object = run_tool(
        &GetObjectStructureTool,
        &storage,
        serde_json::json!({"full_name": name}),
    )
    .await;
    assert_eq!(object["full_name"], "Document.ТестовыйДокумент");
    let form = run_tool(
        &GetFormHandlersTool,
        &storage,
        serde_json::json!({"owner_full_name": name, "form_name": "ФормаВыбора"}),
    )
    .await;
    assert!(form["error"].is_null(), "{form}");
    let profile = run_tool(
        &GetObjectProfileTool,
        &storage,
        serde_json::json!({"full_name": name}),
    )
    .await;
    assert_eq!(profile["forms_total"], 1);
    assert_eq!(profile["modules_total"], 1);
    assert_eq!(
        profile["data_links"]["writes_to_registers"][0],
        "AccumulationRegister.ТестовыйРегистр"
    );
    let posting_nfc = run_tool(
        &PostingMapTool,
        &storage,
        serde_json::json!({"object": "Document.ТестовыйДокумент"}),
    )
    .await;
    let posting_nfd = run_tool(
        &PostingMapTool,
        &storage,
        serde_json::json!({"object": name}),
    )
    .await;
    assert!(posting_nfc["error"].is_null(), "{posting_nfc}");
    assert_eq!(posting_nfc, posting_nfd);
}

#[tokio::test]
async fn object_structure_suggests_despite_name_case() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    // Объекта нет вовсе, но похожий отличается регистром: подбор идёт по ключу
    // в нижнем регистре, поэтому список подсказок не должен быть пустым.
    let res = run_tool(
        &GetObjectStructureTool,
        &storage,
        serde_json::json!({"repo": REPO, "full_name": "Catalog.организациии"}),
    )
    .await;
    assert!(res["error"].is_string());
    let dym = res["did_you_mean"]
        .as_array()
        .expect("did_you_mean должен быть массивом");
    assert!(
        dym.iter()
            .any(|v| v.as_str() == Some("Catalog.Организации")),
        "подсказка обязана предложить объект, отличающийся регистром: {res}"
    );
}

#[tokio::test]
async fn data_links_found_despite_name_case() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    let res = run_tool(
        &GetDataLinksTool,
        &storage,
        serde_json::json!({"repo": REPO, "object": "Catalog.организации", "direction": "in"}),
    )
    .await;
    assert_eq!(
        res["in_total"].as_u64(),
        Some(1),
        "иной регистр давал in_total: 0 — «на объект никто не ссылается»: {res}"
    );
    // В ответе имя показывается так, как записано в конфигурации.
    assert_eq!(res["object"].as_str(), Some("Catalog.Организации"));
}

#[tokio::test]
async fn data_links_out_found_despite_name_case() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    // Направление «на что ссылается» идёт по источнику ребра, у которого
    // колонки-ключа нет вовсе — резолв имени на входе закрывает и его.
    let res = run_tool(
        &GetDataLinksTool,
        &storage,
        serde_json::json!({"repo": REPO, "object": "document.реализациятоваров", "direction": "out"}),
    )
    .await;
    assert_eq!(res["out_total"].as_u64(), Some(2), "{res}");
}

// ── get_data_links: страницы ──────────────────────────────────────────────

/// Записать рёбра `(источник, путь, цель)` одной транзакцией.
async fn seed_links(storage: &Arc<StoragePool>, links: &[(String, String, String)]) {
    let s = storage.get().await.unwrap();
    let tx = s.conn().unchecked_transaction().unwrap();
    for (from, path, to) in links {
        tx.execute(
            "INSERT INTO data_links \
             (repo, from_object, from_path, to_object, link_kind, to_object_key) \
             VALUES (?, ?, ?, ?, 'attr', ?)",
            params![REPO, from, path, to, to.to_lowercase()],
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

/// `n` документов, ссылающихся на `target` одним реквизитом.
async fn seed_incoming_links(storage: &Arc<StoragePool>, target: &str, n: usize) {
    let links: Vec<_> = (0..n)
        .map(|i| {
            (
                format!("Document.Д{i}"),
                "Ссылка".to_string(),
                target.to_string(),
            )
        })
        .collect();
    seed_links(storage, &links).await;
}

/// Пройти направление по страницам так, как это делает клиент: следующий
/// вызов — со смещением и `limit` из подсказки. Возвращает рёбра всех страниц.
async fn page_through_links(
    storage: &Arc<StoragePool>,
    object: &str,
    direction: &str,
    depth: i64,
    limit: usize,
) -> Vec<String> {
    let mut seen = Vec::new();
    let mut offset = 0usize;
    for _ in 0..200 {
        let res = run_tool(
            &GetDataLinksTool,
            storage,
            serde_json::json!({
                "repo": REPO, "object": object, "direction": direction,
                "depth": depth, "limit": limit, "offset": offset
            }),
        )
        .await;
        let edges = res[direction].as_array().expect("рёбра — массив");
        assert!(
            edges.len() <= limit,
            "страница не длиннее limit={limit}: {}",
            edges.len()
        );
        for e in edges {
            seen.push(format!(
                "{}|{}|{}",
                e["from_object"], e["from_path"], e["to_object"]
            ));
        }
        if res[format!("{direction}_has_more")].as_bool() != Some(true) {
            return seen;
        }
        assert!(!edges.is_empty(), "пустая страница зовёт за собой: {res}");
        offset += edges.len();
        let hint = res["hint"].as_str().unwrap_or_default();
        assert!(
            hint.contains(&format!("limit={limit}, offset={offset})")),
            "подсказка ведёт на следующую страницу того же размера: {res}"
        );
    }
    panic!("листание {object} не закончилось за 200 страниц");
}

#[tokio::test]
async fn data_links_cap_hint_depends_on_depth() {
    // На глубине 1 полное число и виды подсчитаны точно — уменьшать depth
    // некуда; глубже совет остаётся.
    let (_tmp, storage) = fresh_storage();
    seed_incoming_links(&storage, "Catalog.Центр", 30).await;
    for (depth, exact) in [(1, true), (2, false)] {
        let res = run_tool(
            &GetDataLinksTool,
            &storage,
            serde_json::json!({"repo": REPO, "object": "Catalog.Центр", "direction": "in", "depth": depth, "limit": 1}),
        )
        .await;
        assert_eq!(res["walk_edges_capped"], serde_json::json!(true), "{res}");
        let hint = res["hint"].as_str().unwrap_or_default();
        assert_eq!(
            hint.contains("подсчитаны точно"),
            exact,
            "depth={depth}: {hint}"
        );
        assert_eq!(
            hint.contains("Уменьшите depth"),
            !exact,
            "depth={depth}: {hint}"
        );
    }
}

#[tokio::test]
async fn data_links_limit_bounds_the_page() {
    let (_tmp, storage) = fresh_storage();
    seed_incoming_links(&storage, "Catalog.Центр", 30).await;
    let res = run_tool(
        &GetDataLinksTool,
        &storage,
        serde_json::json!({"repo": REPO, "object": "Catalog.Центр", "direction": "in", "limit": 10}),
    )
    .await;
    assert_eq!(
        res["in"].as_array().map(|a| a.len()),
        Some(10),
        "limit — потолок рёбер страницы, а не только обхода: {res}"
    );
    assert_eq!(res["in_total"].as_u64(), Some(30), "{res}");
    assert_eq!(res["in_has_more"].as_bool(), Some(true), "{res}");
    assert!(
        res["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("limit=10, offset=10)"),
        "следующая страница — того же размера: {res}"
    );
}

#[tokio::test]
async fn data_links_pages_reach_the_end_past_the_walk_reserve() {
    let (_tmp, storage) = fresh_storage();
    // limit=3 → запас обхода 30 рёбер; страницы за ним обязаны приходить.
    seed_incoming_links(&storage, "Catalog.Центр", 35).await;
    let seen = page_through_links(&storage, "Catalog.Центр", "in", 1, 3).await;
    assert_eq!(seen.len(), 35, "весь набор собран");
    let unique: std::collections::BTreeSet<&String> = seen.iter().collect();
    assert_eq!(unique.len(), 35, "повторов нет");
}

#[tokio::test]
async fn data_links_empty_page_does_not_promise_another() {
    let (_tmp, storage) = fresh_storage();
    // Рёбер больше общего потолка обхода (20 000): страница за ним пуста, и
    // звать за ней снова с тем же смещением нельзя — клиент пошёл бы по кругу.
    seed_incoming_links(&storage, "Catalog.Центр", 20_001).await;
    let res = run_tool(
        &GetDataLinksTool,
        &storage,
        serde_json::json!({
            "repo": REPO, "object": "Catalog.Центр", "direction": "in",
            "limit": 10, "offset": 20_000
        }),
    )
    .await;
    assert_eq!(res["in"].as_array().map(|a| a.len()), Some(0), "{res}");
    assert_eq!(res["in_total"].as_u64(), Some(20_001), "{res}");
    assert_eq!(res["in_has_more"].as_bool(), Some(false), "{res}");
    assert_eq!(res["walk_edges_capped"].as_bool(), Some(true), "{res}");
    assert!(
        !res["hint"].as_str().unwrap_or_default().contains("offset="),
        "готового вызова за пустой страницей быть не должно: {res}"
    );
}

#[tokio::test]
async fn register_writers_found_despite_name_case() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    let res = run_tool(
        &GetRegisterWritersTool,
        &storage,
        serde_json::json!({"repo": REPO, "object": "AccumulationRegister.выручкаисебестоимость"}),
    )
    .await;
    let writers = res["writers"].as_array().expect("writers — массив");
    assert_eq!(
        writers.len(),
        1,
        "иной регистр давал writers: [] — «у регистра нет регистраторов»: {res}"
    );
    assert_eq!(writers[0].as_str(), Some("Document.РеализацияТоваров"));
}

// ── Множественная форма типа и объект, которого нет ───────────────────────
//
// Формы и модули хранят владельца в виде папки выгрузки (`Documents.X`), а
// связи, обращения и права — в единственном числе (`Document.X`). Имя, взятое
// из одной таблицы, давало по другим ноль без единого признака, что объект
// не опознан.

#[tokio::test]
async fn plural_type_form_resolves_like_singular() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    for name in [
        "Documents.РеализацияТоваров",
        "Документы.РеализацияТоваров",
        "documents.реализациятоваров",
    ] {
        let res = run_tool(
            &GetRegisterWritersTool,
            &storage,
            serde_json::json!({"repo": REPO, "object": name}),
        )
        .await;
        assert_eq!(res["writes_to_count"].as_u64(), Some(1), "{name}: {res}");
        assert_eq!(res["object"].as_str(), Some("Document.РеализацияТоваров"));
        assert_eq!(res["found"].as_bool(), Some(true), "{name}: {res}");

        let res = run_tool(
            &GetDataLinksTool,
            &storage,
            serde_json::json!({"repo": REPO, "object": name, "direction": "out"}),
        )
        .await;
        assert_eq!(res["out_total"].as_u64(), Some(2), "{name}: {res}");

        let res = run_tool(
            &GetObjectProfileTool,
            &storage,
            serde_json::json!({"repo": REPO, "full_name": name}),
        )
        .await;
        assert_eq!(res["found"].as_bool(), Some(true), "{name}: {res}");
    }
    let res = run_tool(
        &FindReferencesTool,
        &storage,
        serde_json::json!({"repo": REPO, "object": "Справочники.Организации"}),
    )
    .await;
    assert_eq!(res["data_refs"]["total"].as_u64(), Some(1), "{res}");
    assert_eq!(res["found"].as_bool(), Some(true), "{res}");
}

#[tokio::test]
async fn subordinate_object_with_rights_only_is_not_called_misnamed() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    // Подчинённого объекта в перечне нет, ссылки на него — только в правах
    // ролей. Имя верное: пустая секция страницы — не повод советовать другое.
    let object = "Catalog.Организации.Attribute.ИНН";
    {
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO role_rights (repo, role_name, object_name, right_name, object_name_key) \
                 VALUES (?, 'БазовыеПрава', ?, 'View', ?)",
                params![REPO, object, object.to_lowercase()],
            )
            .unwrap();
    }
    for args in [
        serde_json::json!({"repo": REPO, "object": object}),
        serde_json::json!({"repo": REPO, "object": object, "section": "role_rights"}),
        serde_json::json!({"repo": REPO, "object": object, "section": "data_refs"}),
        serde_json::json!({"repo": REPO, "object": object, "section": "code_usages"}),
    ] {
        let res = run_tool(&FindReferencesTool, &storage, args.clone()).await;
        assert_eq!(res["found"].as_bool(), Some(false), "{args}: {res}");
        assert!(res["hint"].is_null(), "{args}: {res}");
        assert!(res["did_you_mean"].is_null(), "{args}: {res}");
    }
}

#[tokio::test]
async fn missing_object_is_told_apart_from_no_links() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    // Объекта нет в перечне: ноль — это неверное имя, а не «связей нет».
    for (tool, args) in [
        (
            &GetRegisterWritersTool as &dyn IndexTool,
            serde_json::json!({"repo": REPO, "object": "Catalog.Организациии"}),
        ),
        (
            &FindReferencesTool,
            serde_json::json!({"repo": REPO, "object": "Catalog.Организациии"}),
        ),
        (
            &FindReferencesTool,
            serde_json::json!({
                "repo": REPO, "object": "Catalog.Организациии", "section": "data_refs"
            }),
        ),
        (
            &GetDataLinksTool,
            serde_json::json!({"repo": REPO, "object": "Catalog.Организациии"}),
        ),
    ] {
        let res = run_tool(tool, &storage, args).await;
        assert_eq!(
            res["found"].as_bool(),
            Some(false),
            "{}: {res}",
            tool.name()
        );
        assert!(
            res["hint"]
                .as_str()
                .is_some_and(|h| h.contains("нет в перечне")),
            "{}: {res}",
            tool.name()
        );
        assert_eq!(
            res["did_you_mean"][0].as_str(),
            Some("Catalog.Организации"),
            "{}: {res}",
            tool.name()
        );
    }
    // Объект есть, связей такого вида у него нет: это уже ответ, а не ошибка имени.
    let res = run_tool(
        &GetRegisterWritersTool,
        &storage,
        serde_json::json!({"repo": REPO, "object": "Catalog.Организации"}),
    )
    .await;
    assert_eq!(res["found"].as_bool(), Some(true), "{res}");
    assert_eq!(res["writers_count"].as_u64(), Some(0), "{res}");
    assert!(res["hint"].is_null(), "{res}");
    assert!(res["did_you_mean"].is_null(), "{res}");
    // Узел, которого нет в перечне, но связи по нему есть: подсказка не нужна.
    {
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO data_links \
                 (repo, from_object, from_path, to_object, link_kind, to_object_key) \
                 VALUES (?, 'Catalog.Организации', 'Сумма', '*DefinedType.Сумма', 'attr', \
                 '*definedtype.сумма')",
                params![REPO],
            )
            .unwrap();
    }
    let res = run_tool(
        &GetDataLinksTool,
        &storage,
        serde_json::json!({"repo": REPO, "object": "*DefinedType.Сумма", "direction": "in"}),
    )
    .await;
    assert_eq!(res["in_total"].as_u64(), Some(1), "{res}");
    assert_eq!(res["found"].as_bool(), Some(false), "{res}");
    assert!(res["hint"].is_null(), "{res}");
    let outgoing = run_tool(
        &GetDataLinksTool,
        &storage,
        serde_json::json!({"repo": REPO, "object": "*DefinedType.Сумма", "direction": "out"}),
    )
    .await;
    assert_eq!(outgoing["out_total"].as_u64(), Some(0), "{outgoing}");
    assert_eq!(outgoing["found"].as_bool(), Some(false), "{outgoing}");
    assert!(outgoing["did_you_mean"].is_null(), "{outgoing}");
    assert!(outgoing["hint"].is_null(), "{outgoing}");
}

// ── bsl_sql: литералы запроса ─────────────────────────────────────────────
//
// Русский тип в литерале приводится к английскому, только когда литерал
// целиком — ссылка на объект. Раньше замена шла по всему тексту запроса и
// переписывала шаблоны поиска по коду: тот же шаблон через `params` находил
// строки, а литералом — ноль.

#[tokio::test]
async fn bsl_sql_keeps_code_patterns_and_reports_rewritten_refs() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    {
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "UPDATE metadata_objects SET synonym = ?1 WHERE full_name = 'Catalog.Организации'",
                params!["ОткрытьФорму(\"Справочник.Организации.ФормаСписка\")"],
            )
            .unwrap();
    }
    let count = |res: &Value| res["rows"][0][0].as_i64();

    let by_literal = run_tool(
        &BslSqlTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "sql": "SELECT count(*) FROM metadata_objects WHERE synonym LIKE '%(\"Справочник.%'"
        }),
    )
    .await;
    let by_param = run_tool(
        &BslSqlTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "sql": "SELECT count(*) FROM metadata_objects WHERE synonym LIKE ?1",
            "params": ["%(\"Справочник.%"]
        }),
    )
    .await;
    assert_eq!(count(&by_param), Some(1), "{by_param}");
    assert_eq!(
        count(&by_literal),
        count(&by_param),
        "литерал и параметр — один шаблон, ответ один: {by_literal}"
    );
    assert!(by_literal["normalized_literals"].is_null(), "{by_literal}");

    // Ссылка на объект по-прежнему находит строку, и замена названа в ответе.
    let by_ref = run_tool(
        &BslSqlTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "sql": "SELECT count(*) FROM data_links WHERE to_object = 'Справочник.Организации'"
        }),
    )
    .await;
    assert_eq!(count(&by_ref), Some(1), "{by_ref}");
    assert_eq!(
        by_ref["normalized_literals"],
        serde_json::json!([{
            "from": "'Справочник.Организации'",
            "to": "'Catalog.Организации'"
        }]),
        "{by_ref}"
    );

    let raw = run_tool(
        &BslSqlTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "sql": "SELECT 'Документ.Записать', 'Документы.X.СоздатьДокумент'",
            "normalize_object_literals": false,
        }),
    )
    .await;
    assert_eq!(
        raw["rows"],
        serde_json::json!([["Документ.Записать", "Документы.X.СоздатьДокумент"]])
    );
    assert!(raw["normalized_literals"].is_null(), "{raw}");
}

#[tokio::test]
async fn data_path_reports_depth_exhausted() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    {
        // Цепочка длиннее заданной глубины: путь есть, но за один шаг не виден.
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO data_links \
                 (repo, from_object, from_path, to_object, link_kind, to_object_key) \
                 VALUES (?, 'Catalog.Организации', 'Владелец', 'Catalog.НетСвязи', 'attr', ?)",
                params![REPO, "catalog.нетсвязи"],
            )
            .unwrap();
    }
    let res = run_tool(
        &FindDataPathTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "from": "Document.РеализацияТоваров",
            "to": "Catalog.НетСвязи",
            "max_depth": 1
        }),
    )
    .await;
    assert_eq!(res["found"].as_bool(), Some(false));
    assert_eq!(
        res["depth_exhausted"].as_bool(),
        Some(true),
        "«пути нет» обязано отличаться от «не хватило шагов»: {res}"
    );
    assert!(
        res["hint"].is_string(),
        "нужна подсказка со следующим вызовом: {res}"
    );

    // Той же глубины хватает — путь есть и признака обрыва нет.
    let ok = run_tool(
        &FindDataPathTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "from": "Document.РеализацияТоваров",
            "to": "Catalog.НетСвязи",
            "max_depth": 2
        }),
    )
    .await;
    assert_eq!(ok["found"].as_bool(), Some(true), "{ok}");
}

/// Определяемые типы в графе связей: реквизит ведёт в обобщённый узел
/// `*DefinedType.X`, а состав типа записан от узла `DefinedType.X`.
async fn seed_defined_type_fixture() -> (TempDir, Arc<StoragePool>) {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    {
        let s = storage.get().await.unwrap();
        let conn = s.conn();
        for (fqn, mt, nm) in [
            ("Catalog.Контрагенты", "Catalog", "Контрагенты"),
            ("DefinedType.Участник", "DefinedType", "Участник"),
            ("DefinedType.ИНН", "DefinedType", "ИНН"),
            ("Catalog.Партнеры", "Catalog", "Партнеры"),
            ("Catalog.Регионы", "Catalog", "Регионы"),
            ("DefinedType.Договор", "DefinedType", "Договор"),
            ("DefinedType.Сторона", "DefinedType", "Сторона"),
            // Цель, которая есть в перечне, но недостижима: для неизвестного
            // имени советов про глубину и типы нет (#128).
            ("Catalog.НетТакого", "Catalog", "НетТакого"),
        ] {
            conn.execute(
                "INSERT INTO metadata_objects (repo, full_name, meta_type, name, synonym) \
                 VALUES (?, ?, ?, ?, ?)",
                params![REPO, fqn, mt, nm, nm],
            )
            .unwrap();
        }
        bsl_extension::schema::backfill_metadata_object_keys(conn).unwrap();
        for (from, path, to, kind, universal) in [
            (
                "Document.РеализацияТоваров",
                "Контрагент",
                "*DefinedType.Участник",
                "attr",
                1,
            ),
            (
                "DefinedType.Участник",
                "",
                "Catalog.Контрагенты",
                "defined_type_content",
                0,
            ),
            (
                "DefinedType.Участник",
                "",
                "Catalog.Партнеры",
                "defined_type_content",
                0,
            ),
            // Путь к `Catalog.Соглашения` через тип той же длины, что и без него.
            (
                "DefinedType.Участник",
                "",
                "Catalog.Соглашения",
                "defined_type_content",
                0,
            ),
            // Обходной путь к `Catalog.Партнеры` без типа — три ребра.
            (
                "Document.РеализацияТоваров",
                "Договор",
                "Catalog.Договоры",
                "attr",
                0,
            ),
            (
                "Catalog.Договоры",
                "Соглашение",
                "Catalog.Соглашения",
                "attr",
                0,
            ),
            (
                "Catalog.Соглашения",
                "Партнер",
                "Catalog.Партнеры",
                "attr",
                0,
            ),
            // Цель вне состава встреченного типа: найденный путь не короче.
            ("Catalog.Соглашения", "Регион", "Catalog.Регионы", "attr", 0),
            // Тип, весь состав которого обход проходит и без него.
            (
                "Catalog.Регионы",
                "Договор",
                "*DefinedType.Договор",
                "attr",
                1,
            ),
            (
                "DefinedType.Договор",
                "",
                "Catalog.Договоры",
                "defined_type_content",
                0,
            ),
            (
                "Catalog.Регионы",
                "ОсновнойДоговор",
                "Catalog.Договоры",
                "attr",
                0,
            ),
            // Второй тип с `Catalog.Партнеры` в составе — на шаг дальше первого.
            (
                "Catalog.Договоры",
                "Сторона",
                "*DefinedType.Сторона",
                "attr",
                1,
            ),
            (
                "DefinedType.Сторона",
                "",
                "Catalog.Партнеры",
                "defined_type_content",
                0,
            ),
            // Второй тип того же документа — после типа со ссылочным составом.
            (
                "Document.РеализацияТоваров",
                "ИНН",
                "*DefinedType.ИНН",
                "attr",
                1,
            ),
            // Тип в составе подсистемы: тот же узел обхода, что и через реквизит.
            (
                "Subsystem.Продажи",
                "",
                "DefinedType.Участник",
                "subsystem_content",
                0,
            ),
            (
                "Subsystem.Продажи",
                "",
                "Document.РеализацияТоваров",
                "subsystem_content",
                0,
            ),
            // Ребро обратно в тип: обход от типа приходит к нему повторно.
            (
                "Catalog.Контрагенты",
                "Роль",
                "*DefinedType.Участник",
                "attr",
                1,
            ),
            // Тип без ссылочного состава (строка): рёбер `defined_type_content` нет.
            // Два реквизита — тип встречается обходу дважды.
            ("Catalog.Страны", "ИНН", "*DefinedType.ИНН", "attr", 1),
            (
                "Catalog.Страны",
                "ИННПредставителя",
                "*DefinedType.ИНН",
                "attr",
                1,
            ),
            // Подсистема верхнего уровня: на второй шаг тип приходит и из состава
            // подсистемы (`DefinedType.Участник`), и по реквизиту справочника.
            (
                "Subsystem.Верх",
                "",
                "Subsystem.Продажи",
                "subsystem_content",
                0,
            ),
            (
                "Subsystem.Верх",
                "",
                "Catalog.Контрагенты",
                "subsystem_content",
                0,
            ),
            // Объект состава `Catalog.Ячейки` обход без параметра посещает на
            // третьем шаге, а через тип он на втором.
            ("Catalog.Склады", "Место", "*DefinedType.Место", "attr", 1),
            (
                "DefinedType.Место",
                "",
                "Catalog.Ячейки",
                "defined_type_content",
                0,
            ),
            ("Catalog.Склады", "Зона", "Catalog.Зоны", "attr", 0),
            ("Catalog.Зоны", "Ряд", "Catalog.Ряды", "attr", 0),
            ("Catalog.Ряды", "Ячейка", "Catalog.Ячейки", "attr", 0),
            ("Catalog.Ячейки", "Стеллаж", "Catalog.Стеллажи", "attr", 0),
            // Прочие обобщённые узлы остаются концом пути.
            (
                "Document.РеализацияТоваров",
                "Основание",
                "*CatalogRef",
                "attr",
                1,
            ),
        ] {
            conn.execute(
                "INSERT INTO data_links \
                 (repo, from_object, from_path, to_object, link_kind, is_universal, to_object_key) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![REPO, from, path, to, kind, universal, to.to_lowercase()],
            )
            .unwrap();
        }
    }
    (_tmp, storage)
}

async fn find_data_path_with(
    storage: &Arc<StoragePool>,
    from: &str,
    to: &str,
    max_depth: i64,
    through_types: bool,
) -> serde_json::Value {
    let mut args =
        serde_json::json!({"repo": REPO, "from": from, "to": to, "max_depth": max_depth});
    if through_types {
        args["through_defined_types"] = serde_json::json!(true);
    }
    run_tool(&FindDataPathTool, storage, args).await
}

#[tokio::test]
async fn data_path_reports_skipped_defined_types() {
    let (_tmp, storage) = seed_defined_type_fixture().await;
    let find = |from: &'static str, to: &'static str, max_depth: i64| {
        let storage = storage.clone();
        async move { find_data_path_with(&storage, from, to, max_depth, false).await }
    };

    // По умолчанию тип — конец пути: пути нет и на глубине, где он есть через
    // тип, но ответ называет причину и даёт вызов с параметром.
    let res = find("Document.РеализацияТоваров", "Catalog.Контрагенты", 4).await;
    assert_eq!(res["found"].as_bool(), Some(false), "{res}");
    assert_eq!(res["defined_types_skipped"].as_bool(), Some(true), "{res}");
    assert!(
        res["hint"]
            .as_str()
            .is_some_and(|h| h.contains("max_depth=4, through_defined_types=true")),
        "{res}"
    );

    // Путь через тип в два шага помещается в `max_depth=2`: вызов той же глубины.
    let res = find("Document.РеализацияТоваров", "Catalog.Контрагенты", 2).await;
    assert!(
        res["hint"]
            .as_str()
            .is_some_and(|h| h.contains("max_depth=2, through_defined_types=true")),
        "{res}"
    );

    // Тип встречен на последнем шаге: в ту же глубину путь через него не
    // помещается, вызов с типами — глубже и первым, затем вызов «глубже» без них.
    let res = find("Document.РеализацияТоваров", "Catalog.Контрагенты", 1).await;
    assert_eq!(res["defined_types_skipped"].as_bool(), Some(true), "{res}");
    let hint = res["hint"].as_str().unwrap_or_default();
    let with_types = hint.find("max_depth=3, through_defined_types=true");
    let deeper = hint.find("max_depth=3)");
    assert!(
        with_types.is_some() && deeper.is_some() && with_types < deeper,
        "{res}"
    );

    // Старт с самого типа: рёбер из него нет, ответ тоже называет причину;
    // путь через состав — один шаг, вызов той же глубины.
    for from in ["*DefinedType.Участник", "*DefinedType.участник"] {
        let res = find(from, "Catalog.Контрагенты", 1).await;
        assert_eq!(res["found"].as_bool(), Some(false), "{from}: {res}");
        assert_eq!(
            res["defined_types_skipped"].as_bool(),
            Some(true),
            "{from}: {res}"
        );
        assert!(
            res["hint"]
                .as_str()
                .is_some_and(|h| h.contains("max_depth=1, through_defined_types=true")),
            "{from}: {res}"
        );
    }

    // Тип без ссылочного состава признака не даёт, и при старте с него тоже.
    for from in ["Catalog.Страны", "*DefinedType.ИНН"] {
        let res = find(from, "Catalog.Контрагенты", 4).await;
        assert_eq!(res["found"].as_bool(), Some(false), "{from}: {res}");
        assert!(res["defined_types_skipped"].is_null(), "{from}: {res}");
        assert!(res["hint"].is_null(), "{from}: {res}");
    }
    // Состав встреченных типов обход уже посетил: признака нет.
    let res = find("Catalog.Регионы", "Catalog.НетТакого", 4).await;
    assert_eq!(res["found"].as_bool(), Some(false), "{res}");
    assert!(res["defined_types_skipped"].is_null(), "{res}");
    // На меньшей глубине состав первого типа (`DefinedType.Договор`) посещён,
    // а у второго (`DefinedType.Сторона`) нет: признак по второму, глубже.
    let res = find("Catalog.Регионы", "Catalog.НетТакого", 2).await;
    assert_eq!(res["defined_types_skipped"].as_bool(), Some(true), "{res}");
    assert!(
        res["hint"]
            .as_str()
            .is_some_and(|h| h.contains("max_depth=4, through_defined_types=true")),
        "{res}"
    );
    // Известный пропуск: объект состава посещён, но глубже, чем через тип.
    // Признака нет, хотя с параметром путь находится в той же глубине.
    let res = find("Catalog.Склады", "Catalog.Стеллажи", 3).await;
    assert_eq!(res["found"].as_bool(), Some(false), "{res}");
    assert_eq!(res["depth_exhausted"].as_bool(), Some(true), "{res}");
    assert!(res["defined_types_skipped"].is_null(), "{res}");
    let res = find_data_path_with(&storage, "Catalog.Склады", "Catalog.Стеллажи", 3, true).await;
    assert_eq!(res["path"].as_array().map(Vec::len), Some(3), "{res}");
    // Подсказка «глубже» без параметра параметра не добавляет.
    let res = find("Catalog.Страны", "Catalog.Контрагенты", 1).await;
    assert!(
        res["hint"]
            .as_str()
            .is_some_and(|h| !h.contains("through_defined_types")),
        "{res}"
    );

    // Узел `*DefinedType.X` — конец ребра реквизита, регистр имени не важен (#234).
    for to in ["*DefinedType.ИНН", "*DefinedType.инн", "*definedtype.ИНН"] {
        let res = find("Catalog.Страны", to, 1).await;
        assert_eq!(res["found"].as_bool(), Some(true), "{to}: {res}");
    }
    // Цель — сам тип, даже без состава: через ребро реквизита без параметра
    // она не достигается, ответ даёт вызов с параметром.
    for to in ["DefinedType.ИНН", "definedtype.инн"] {
        let res = find("Catalog.Страны", to, 1).await;
        assert_eq!(res["found"].as_bool(), Some(false), "{to}: {res}");
        assert_eq!(
            res["defined_types_skipped"].as_bool(),
            Some(true),
            "{to}: {res}"
        );
        assert!(
            res["hint"]
                .as_str()
                .is_some_and(|h| h.contains("max_depth=1, through_defined_types=true")),
            "{to}: {res}"
        );
    }
    // Цель-тип на той же глубине, что и тип со ссылочным составом, встреченный
    // раньше: путь к цели короче, вызов той же глубины.
    let res = find("Document.РеализацияТоваров", "DefinedType.ИНН", 1).await;
    assert!(
        res["hint"]
            .as_str()
            .is_some_and(|h| h.contains("max_depth=1, through_defined_types=true")),
        "{res}"
    );

    // Тип, уже пройденный как `DefinedType.X` из состава подсистемы, ничего не
    // добавляет: признака нет.
    let res = find("Subsystem.Продажи", "Catalog.НетТакого", 4).await;
    assert_eq!(res["found"].as_bool(), Some(false), "{res}");
    assert!(res["defined_types_skipped"].is_null(), "{res}");
    // Без параметра встреченный тип не считается посещённым узлом: обход и
    // visited_nodes те же, что у выпуска.
    assert_eq!(res["visited_nodes"].as_u64(), Some(15), "{res}");
    let res = find("Document.РеализацияТоваров", "Catalog.НетТакого", 4).await;
    assert_eq!(res["visited_nodes"].as_u64(), Some(12), "{res}");
    // И на последнем шаге: тип пришёл из состава подсистемы раньше, чем по
    // реквизиту, — его состав откроет более глубокий обход и без параметра.
    let res = find("Subsystem.Верх", "Catalog.НетТакого", 2).await;
    assert_eq!(res["depth_exhausted"].as_bool(), Some(true), "{res}");
    assert!(res["defined_types_skipped"].is_null(), "{res}");
    // Но если цель — `*DefinedType.X`, то `DefinedType.X` из состава подсистемы
    // с параметром и есть цель: путь в один шаг.
    let res = find("Subsystem.Продажи", "*DefinedType.Участник", 1).await;
    assert_eq!(res["found"].as_bool(), Some(false), "{res}");
    assert!(
        res["hint"]
            .as_str()
            .is_some_and(|h| h.contains("max_depth=1, through_defined_types=true")),
        "{res}"
    );
    let res = find("Subsystem.Продажи", "*DefinedType.Участник", 4).await;
    assert_eq!(res["path"].as_array().map(Vec::len), Some(2), "{res}");
    assert_eq!(res["defined_types_skipped"].as_bool(), Some(true), "{res}");

    // Найден обходной путь, а через тип он точно короче (цель в составе типа):
    // ответ называет тип и длины.
    let res = find("Document.РеализацияТоваров", "Catalog.Партнеры", 3).await;
    assert_eq!(res["path"].as_array().map(Vec::len), Some(3), "{res}");
    assert_eq!(res["defined_types_skipped"].as_bool(), Some(true), "{res}");
    let hint = res["hint"].as_str().unwrap_or_default();
    assert!(
        hint.contains("'DefinedType.Участник'")
            && hint.contains("2 шаг(а) вместо 3")
            && hint.contains("max_depth=3, through_defined_types=true"),
        "{res}"
    );
    // Описание инструмента называет оба случая признака, цель-тип и пропуск
    // при упоре в max_depth — всё, что проверено выше.
    let text = FindDataPathTool.description();
    for claim in [
        "если путь найден, а через встреченный тип он точно короче",
        "есть объект состава, которого обход не посетил, или сам тип — цель",
        "Если обход упёрся в max_depth, отсутствие признака путь через тип не исключает",
    ] {
        assert!(text.contains(claim), "{claim}: {text}");
    }
    // Найденный путь не длиннее пути через тип, или цель не в составе
    // встреченного типа, — ответ прежний.
    for to in ["Catalog.Договоры", "Catalog.Соглашения", "Catalog.Регионы"]
    {
        let res = find("Document.РеализацияТоваров", to, 4).await;
        assert_eq!(res["found"].as_bool(), Some(true), "{to}: {res}");
        assert!(res["defined_types_skipped"].is_null(), "{to}: {res}");
        assert!(res["hint"].is_null(), "{to}: {res}");
    }
}

#[tokio::test]
async fn data_path_goes_through_defined_type() {
    let (_tmp, storage) = seed_defined_type_fixture().await;
    let find_from = |from: &'static str, to: &'static str, max_depth: i64| {
        let storage = storage.clone();
        async move { find_data_path_with(&storage, from, to, max_depth, true).await }
    };
    let find =
        |to: &'static str, max_depth: i64| find_from("Document.РеализацияТоваров", to, max_depth);

    // Реквизит → определяемый тип → объект из его состава: два ребра.
    let res = find("Catalog.Контрагенты", 2).await;
    assert_eq!(res["found"].as_bool(), Some(true), "{res}");
    assert_eq!(
        res["path"],
        serde_json::json!([
            {
                "from_object": "Document.РеализацияТоваров",
                "from_path": "Контрагент",
                "to_object": "*DefinedType.Участник",
                "link_kind": "attr",
            },
            {
                "from_object": "DefinedType.Участник",
                "from_path": "",
                "to_object": "Catalog.Контрагенты",
                "link_kind": "defined_type_content",
            },
        ]),
        "{res}"
    );

    // Определяемый тип — обычный шаг пути: на одном шаге объект не виден.
    let short = find("Catalog.Контрагенты", 1).await;
    assert_eq!(short["found"].as_bool(), Some(false), "{short}");
    assert_eq!(short["depth_exhausted"].as_bool(), Some(true), "{short}");
    // Подсказка «глубже» сохраняет режим обхода.
    assert!(
        short["hint"]
            .as_str()
            .is_some_and(|h| h.contains("max_depth=3, through_defined_types=true")),
        "{short}"
    );

    // Сам тип — цель в один шаг, со звёздочкой и без, в другом регистре.
    for to in [
        "DefinedType.Участник",
        "*DefinedType.Участник",
        "*DefinedType.участник",
        "*definedtype.Участник",
    ] {
        let res = find(to, 1).await;
        assert_eq!(res["found"].as_bool(), Some(true), "{to}: {res}");
        assert_eq!(res["path"].as_array().map(Vec::len), Some(1), "{to}: {res}");
    }

    // Обход от типа, записанного со звёздочкой, идёт по его составу.
    for from in ["*DefinedType.Участник", "*DefinedType.участник"] {
        let res = find_from(from, "Catalog.Контрагенты", 1).await;
        assert_eq!(res["found"].as_bool(), Some(true), "{from}: {res}");
    }

    // Путь от типа обратно к нему же: через справочник, два ребра.
    let res = find_from("*DefinedType.Участник", "DefinedType.Участник", 4).await;
    assert_eq!(res["path"].as_array().map(Vec::len), Some(2), "{res}");

    // Старт со звёздочкой и без — один и тот же узел: ребро обратно в
    // `*DefinedType.X` не добавляет посещённого.
    let star = find_from("*DefinedType.Участник", "Catalog.НетТакого", 4).await;
    let plain = find_from("DefinedType.Участник", "Catalog.НетТакого", 4).await;
    assert_eq!(star["found"].as_bool(), Some(false), "{star}");
    assert!(star["defined_types_skipped"].is_null(), "{star}");
    assert_eq!(
        star["visited_nodes"], plain["visited_nodes"],
        "{star} / {plain}"
    );

    // Тип, достижимый и через реквизит (`*DefinedType.X`), и из состава
    // подсистемы (`DefinedType.X`), — один узел: посещённых 14, а не 15
    // (подсистема, документ, четыре типа, шесть справочников, регистр, `*CatalogRef`).
    let res = find_from("Subsystem.Продажи", "Catalog.НетТакого", 4).await;
    assert_eq!(res["found"].as_bool(), Some(false), "{res}");
    assert_eq!(res["visited_nodes"].as_u64(), Some(14), "{res}");

    // Через тип путь короче обходного: два ребра вместо трёх.
    let res = find("Catalog.Партнеры", 4).await;
    assert_eq!(res["path"].as_array().map(Vec::len), Some(2), "{res}");
    // Цель — тип без состава: одно ребро.
    let res = find_from("Catalog.Страны", "*DefinedType.инн", 1).await;
    assert_eq!(res["path"].as_array().map(Vec::len), Some(1), "{res}");

    // `*CatalogRef` не определяемый тип: звёздочка у него не снимается.
    assert_eq!(find("*CatalogRef", 1).await["found"].as_bool(), Some(true));
    assert_eq!(find("CatalogRef", 2).await["found"].as_bool(), Some(false));
}

#[tokio::test]
async fn get_object_structure_reports_missing() {
    let (_tmp, storage) = fresh_storage();
    let res = run_tool(
        &GetObjectStructureTool,
        &storage,
        serde_json::json!({"repo": REPO, "full_name": "Catalog.НетТакого"}),
    )
    .await;
    assert!(res["error"].is_string());
}

#[tokio::test]
async fn get_object_structure_validates_full_name() {
    let (_tmp, storage) = fresh_storage();
    let res = run_tool(
        &GetObjectStructureTool,
        &storage,
        serde_json::json!({"repo": REPO}), // нет full_name
    )
    .await;
    assert!(
        res["error"].as_str().unwrap_or("").contains("full_name"),
        "ошибка должна упоминать missing full_name: {:?}",
        res
    );
}

#[tokio::test]
async fn get_object_structure_batch_full_names() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        for (fqn, mt, nm) in [
            ("Catalog.Контрагенты", "Catalog", "Контрагенты"),
            (
                "Document.РеализацияТоваровУслуг",
                "Document",
                "РеализацияТоваровУслуг",
            ),
        ] {
            s.conn()
                .execute(
                    "INSERT INTO metadata_objects (repo, full_name, meta_type, name, synonym) \
                     VALUES (?, ?, ?, ?, ?)",
                    params![REPO, fqn, mt, nm, nm],
                )
                .unwrap();
        }
    }
    let res = run_tool(
        &GetObjectStructureTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "full_names": [
                "Catalog.Контрагенты",
                "Document.РеализацияТоваровУслуг",
                "Catalog.НетТакого"
            ]
        }),
    )
    .await;
    let results = res["results"]
        .as_array()
        .expect("массовый режим должен вернуть массив results");
    assert_eq!(
        results.len(),
        3,
        "три запрошенных объекта — три результата по порядку"
    );
    assert_eq!(results[0]["meta_type"].as_str(), Some("Catalog"));
    assert_eq!(results[0]["name"].as_str(), Some("Контрагенты"));
    assert_eq!(results[1]["meta_type"].as_str(), Some("Document"));
    // несуществующий объект → свой слот с error + did_you_mean, не валит весь батч
    assert!(
        results[2]["error"].is_string(),
        "несуществующий объект должен дать error в своём слоте: {:?}",
        results[2]
    );
    assert!(results[2]["did_you_mean"].is_array());
}

#[tokio::test]
async fn get_object_structure_batch_non_string_element() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO metadata_objects (repo, full_name, meta_type, name, synonym) \
                 VALUES (?, ?, ?, ?, ?)",
                params![
                    REPO,
                    "Catalog.Контрагенты",
                    "Catalog",
                    "Контрагенты",
                    "Контрагенты"
                ],
            )
            .unwrap();
    }
    let res = run_tool(
        &GetObjectStructureTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "full_names": ["Catalog.Контрагенты", 42, "Catalog.Контрагенты"]
        }),
    )
    .await;
    let results = res["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["meta_type"].as_str(), Some("Catalog"));
    // нестроковый элемент → {error} строго на своей позиции, соседи не страдают
    assert!(
        results[1]["error"]
            .as_str()
            .unwrap_or("")
            .contains("строкой"),
        "нестроковый элемент должен дать error на своей позиции: {:?}",
        results[1]
    );
    assert_eq!(results[2]["meta_type"].as_str(), Some("Catalog"));
}

#[tokio::test]
async fn get_object_structure_batch_empty_list() {
    let (_tmp, storage) = fresh_storage();
    let res = run_tool(
        &GetObjectStructureTool,
        &storage,
        serde_json::json!({"repo": REPO, "full_names": []}),
    )
    .await;
    let results = res["results"]
        .as_array()
        .expect("пустой батч → пустой results");
    assert!(results.is_empty());
}

// ── get_form_handlers ─────────────────────────────────────────────────────

#[tokio::test]
async fn get_form_handlers_returns_array() {
    let (_tmp, storage) = fresh_storage();
    let handlers_json = serde_json::json!([
        {"event": "ПриОткрытии", "handler": "ПриОткрытии"},
        {"event": "ПередЗакрытием", "handler": "ОбработатьЗакрытие"}
    ])
    .to_string();
    {
        let s = storage.get().await.unwrap();
        // Боевой формат хранения — папка выгрузки (plural): 'Documents.X'.
        s.conn()
            .execute(
                "INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json) \
                 VALUES (?, ?, ?, ?)",
                params![
                    REPO,
                    "Documents.Реализация",
                    "ФормаДокумента",
                    handlers_json
                ],
            )
            .unwrap();
    }
    // Запрос в singular-формате ('Document.X') должен найти строку через
    // нормализацию meta_type_to_folder.
    let res = run_tool(
        &GetFormHandlersTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "owner_full_name": "Document.Реализация",
            "form_name": "ФормаДокумента"
        }),
    )
    .await;
    let arr = res["handlers"].as_array().expect("handlers — массив");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["event"].as_str(), Some("ПриОткрытии"));
    assert_eq!(arr[1]["handler"].as_str(), Some("ОбработатьЗакрытие"));
    assert_eq!(
        res["owner_full_name"].as_str(),
        Some("Documents.Реализация"),
        "в ответе — реально сматченный ключ БД"
    );

    // Plural-формат принимается как есть.
    let res2 = run_tool(
        &GetFormHandlersTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "owner_full_name": "Documents.Реализация",
            "form_name": "ФормаДокумента"
        }),
    )
    .await;
    assert_eq!(
        res2["handlers"].as_array().map(|a| a.len()),
        Some(2),
        "plural-формат тоже находит форму"
    );
}

#[tokio::test]
async fn get_form_handlers_unknown_form_lists_available() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        for form in &["ФормаДокумента", "ФормаСписка"] {
            s.conn()
                .execute(
                    "INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json) \
                     VALUES (?, ?, ?, '[]')",
                    params![REPO, "Documents.Реализация", form],
                )
                .unwrap();
        }
    }
    // Форма не существует → error + available_forms с реальными формами владельца.
    let res = run_tool(
        &GetFormHandlersTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "owner_full_name": "Document.Реализация",
            "form_name": "НетТакойФормы"
        }),
    )
    .await;
    assert!(res["error"]
        .as_str()
        .unwrap_or("")
        .contains("form not found"));
    let available: Vec<&str> = res["available_forms"]
        .as_array()
        .expect("available_forms — массив")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(available, vec!["ФормаДокумента", "ФормаСписка"]);

    // Владелец не существует → error + hint про формат, без available_forms.
    let res2 = run_tool(
        &GetFormHandlersTool,
        &storage,
        serde_json::json!({
            "repo": REPO,
            "owner_full_name": "Document.НетТакого",
            "form_name": "ФормаДокумента"
        }),
    )
    .await;
    assert!(res2["error"]
        .as_str()
        .unwrap_or("")
        .contains("form not found"));
    assert!(res2["hint"].as_str().unwrap_or("").contains("Document.X"));
    assert!(res2["available_forms"].is_null());
}

// ── get_event_subscriptions ───────────────────────────────────────────────

#[tokio::test]
async fn get_event_subscriptions_lists_all_when_no_filters() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        for (name, ev, m, p) in &[
            ("Sub1", "ПриЗаписи", "Логирование", "Записать"),
            ("Sub2", "ПередЗаписью", "Аудит", "Проверить"),
        ] {
            s.conn()
                .execute(
                    "INSERT INTO event_subscriptions (repo, name, event, handler_module, handler_proc, sources_json) \
                     VALUES (?, ?, ?, ?, ?, '[]')",
                    params![REPO, name, ev, m, p],
                )
                .unwrap();
        }
    }
    let res = run_tool(
        &GetEventSubscriptionsTool,
        &storage,
        serde_json::json!({"repo": REPO}),
    )
    .await;
    assert_eq!(res["count"].as_u64(), Some(2));
    assert_eq!(res["subscriptions"].as_array().map(|a| a.len()), Some(2));
}

/// Модель заполняет необязательный фильтр пустой строкой: это «не задан», а не
/// отбор, под который не подходит ничего.
#[tokio::test]
async fn empty_filters_are_not_set() {
    let (_tmp, storage) = fresh_storage();
    seed_platform_call_in_loop(&storage, 1).await;
    storage
        .get()
        .await
        .unwrap()
        .conn()
        .execute(
            "INSERT INTO event_subscriptions (repo, name, event, handler_module, handler_proc, sources_json) \
             VALUES (?, 'Sub', 'ПриЗаписи', 'M', 'P', '[\"cfg:CatalogObject.Товары\"]')",
            params![REPO],
        )
        .unwrap();
    let args = serde_json::json!({"repo": REPO, "source": ""});
    let res = run_tool(&GetEventSubscriptionsTool, &storage, args).await;
    assert_eq!(res["count"].as_u64(), Some(1), "{res}");
    let callee = "ЗаписьЖурналаРегистрации";
    for filter in ["caller", "path"] {
        let args = serde_json::json!({"callee": callee, filter: " "});
        let res = run_query_call_sites(&storage, args).await;
        assert_eq!(res["count"].as_u64(), Some(1), "{filter}: {res}");
    }
    let args = serde_json::json!({"callee": "", "caller": "", "path": ""});
    let res = run_query_call_sites(&storage, args).await;
    assert!(
        res["error"].as_str().unwrap().contains("нужно сужение"),
        "{res}"
    );
}

#[tokio::test]
async fn get_event_subscriptions_filters_by_handler_module() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        for (name, m) in &[("A", "ModX"), ("B", "ModY"), ("C", "ModX")] {
            s.conn()
                .execute(
                    "INSERT INTO event_subscriptions (repo, name, event, handler_module, handler_proc, sources_json) \
                     VALUES (?, ?, 'E', ?, 'P', '[]')",
                    params![REPO, name, m],
                )
                .unwrap();
        }
    }
    let res = run_tool(
        &GetEventSubscriptionsTool,
        &storage,
        serde_json::json!({"repo": REPO, "handler_module": "ModX"}),
    )
    .await;
    assert_eq!(res["count"].as_u64(), Some(2), "filter ModX → 2 совпадения");
}

#[tokio::test]
async fn get_event_subscriptions_filters_by_source() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        for (name, sources) in &[
            ("SubZakaz", r#"["cfg:DocumentObject.ЗаказКлиента"]"#),
            ("SubVariant", r#"["cfg:CatalogObject.ВариантыОтчетов"]"#),
            (
                "SubMulti",
                r#"["cfg:CatalogObject.Контрагенты","cfg:DocumentObject.ЗаказКлиента"]"#,
            ),
        ] {
            s.conn()
                .execute(
                    "INSERT INTO event_subscriptions (repo, name, event, handler_module, handler_proc, sources_json) \
                     VALUES (?, ?, 'ПередЗаписью', 'M', 'P', ?)",
                    params![REPO, name, sources],
                )
                .unwrap();
        }
    }
    // Полное имя в singular-формате → матчит DocumentObject-источник.
    let res = run_tool(
        &GetEventSubscriptionsTool,
        &storage,
        serde_json::json!({"repo": REPO, "source": "Document.ЗаказКлиента"}),
    )
    .await;
    assert_eq!(
        res["count"].as_u64(),
        Some(2),
        "ЗаказКлиента в двух подписках"
    );
    assert_eq!(res["total"].as_u64(), Some(2));

    // Короткое имя (без типа) — тот же результат, регистр игнорируется.
    let res2 = run_tool(
        &GetEventSubscriptionsTool,
        &storage,
        serde_json::json!({"repo": REPO, "source": "заказклиента"}),
    )
    .await;
    assert_eq!(res2["count"].as_u64(), Some(2));

    // Несуществующий источник → пусто.
    let res3 = run_tool(
        &GetEventSubscriptionsTool,
        &storage,
        serde_json::json!({"repo": REPO, "source": "Document.НетТакого"}),
    )
    .await;
    assert_eq!(res3["count"].as_u64(), Some(0));
}

// ── Регистр и русские имена в фильтрах ────────────────────────────────────
//
// Имена в 1С регистронезависимы, а сравнение шло побайтно: роль, форма,
// элемент формы, событие и модуль подписки в другом регистре давали пустой
// ответ или «not found».

#[tokio::test]
async fn role_rights_accept_role_in_any_case_and_russian_prefix() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    {
        let s = storage.get().await.unwrap();
        let conn = s.conn();
        conn.execute(
            "INSERT INTO metadata_objects (repo, full_name, meta_type, name) \
             VALUES (?, 'Role.БазовыеПрава', 'Role', 'БазовыеПрава')",
            params![REPO],
        )
        .unwrap();
        bsl_extension::schema::backfill_metadata_object_keys(conn).unwrap();
        for object in ["Catalog.Организации", "Catalog.Организации.Attribute.ИНН"]
        {
            conn.execute(
                "INSERT INTO role_rights (repo, role_name, object_name, right_name, object_name_key) \
                 VALUES (?, 'БазовыеПрава', ?, 'Read', ?)",
                params![REPO, object, object.to_lowercase()],
            )
            .unwrap();
        }
    }
    for role in [
        "БазовыеПрава",
        "базовыеправа",
        "Role.БАЗОВЫЕПРАВА",
        "Роль.БазовыеПрава",
        "роль.базовыеправа",
    ] {
        let res = run_tool(
            &GetRoleRightsTool,
            &storage,
            serde_json::json!({"repo": REPO, "role": role}),
        )
        .await;
        assert_eq!(res["objects_count"].as_u64(), Some(2), "{role}: {res}");
        // В ответе роль названа так, как записана в конфигурации.
        assert_eq!(res["role"].as_str(), Some("БазовыеПрава"), "{role}: {res}");
    }
    // Подчинённый объект: русский вид и иной регистр имени.
    for object in [
        "Catalog.Организации.Attribute.ИНН",
        "Справочник.Организации.Реквизит.ИНН",
        "справочник.организации.реквизит.инн",
    ] {
        let res = run_tool(
            &GetRoleRightsTool,
            &storage,
            serde_json::json!({"repo": REPO, "object": object}),
        )
        .await;
        assert_eq!(res["roles_count"].as_u64(), Some(1), "{object}: {res}");
    }
}

#[tokio::test]
async fn form_handlers_ignore_case_of_owner_form_and_element() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    let handlers_json = serde_json::json!([
        {"event": "ПриОткрытии", "handler": "ПриОткрытии"},
        {"event": "ПриИзменении", "handler": "ТоварыПриИзменении", "element": "Товары"},
        {"event": "Выбор", "handler": "ТоварыВыбор", "element": "Товары"}
    ])
    .to_string();
    {
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json) \
                 VALUES (?, 'Documents.РеализацияТоваров', 'ФормаДокумента', ?)",
                params![REPO, handlers_json],
            )
            .unwrap();
    }
    for (owner, form) in [
        ("Document.РеализацияТоваров", "ФормаДокумента"),
        ("document.реализациятоваров", "ФормаДокумента"),
        ("Document.РеализацияТоваров", "формадокумента"),
        ("Документ.РЕАЛИЗАЦИЯТОВАРОВ", "ФОРМАДОКУМЕНТА"),
    ] {
        let res = run_tool(
            &GetFormHandlersTool,
            &storage,
            serde_json::json!({"repo": REPO, "owner_full_name": owner, "form_name": form}),
        )
        .await;
        assert_eq!(
            res["handlers_total"].as_u64(),
            Some(3),
            "{owner}/{form}: {res}"
        );
        // Имена в ответе — из базы: их копируют в следующий вызов.
        assert_eq!(res["form_name"].as_str(), Some("ФормаДокумента"), "{res}");
        assert_eq!(
            res["owner_full_name"].as_str(),
            Some("Documents.РеализацияТоваров"),
            "{res}"
        );
    }
    // Все формы объекта — владелец в другом регистре.
    let res = run_tool(
        &GetFormHandlersTool,
        &storage,
        serde_json::json!({"repo": REPO, "owner_full_name": "document.реализациятоваров"}),
    )
    .await;
    assert_eq!(res["forms_total"].as_u64(), Some(1), "{res}");
    // Фильтр по элементу формы.
    for element in ["Товары", "товары", "ТОВАРЫ"] {
        let res = run_tool(
            &GetFormHandlersTool,
            &storage,
            serde_json::json!({
                "repo": REPO,
                "owner_full_name": "Document.РеализацияТоваров",
                "form_name": "ФормаДокумента",
                "element": element
            }),
        )
        .await;
        assert_eq!(res["handlers_shown"].as_u64(), Some(2), "{element}: {res}");
    }
}

#[tokio::test]
async fn form_handlers_find_stored_decomposed_names_without_metadata_owner() {
    let storage = Storage::open_in_memory().unwrap();
    storage.apply_schema_extensions(SCHEMA_EXTENSIONS).unwrap();
    let owner = "Documents.Краи\u{306}";
    let form = "Основнои\u{306}";
    let handlers = serde_json::json!([{"event": "Выбор", "element": "Краи\u{306}"}]).to_string();
    storage
        .conn()
        .execute(
            "INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json)
             VALUES (?, ?, ?, ?)",
            params![REPO, owner, form, handlers],
        )
        .unwrap();
    let pool = StoragePool::single(storage);
    for query in ["Document.КРАЙ", "documents.край", "Документ.Край"] {
        let response = run_tool(
            &GetFormHandlersTool,
            &pool,
            serde_json::json!({
                "repo": REPO, "owner_full_name": query, "form_name": "основной", "element": "край"
            }),
        )
        .await;
        assert_eq!(response["owner_full_name"], owner, "{query}: {response}");
        assert_eq!(response["form_name"], form, "{query}: {response}");
        assert_eq!(response["handlers_shown"], 1, "{query}: {response}");
    }
}

#[tokio::test]
async fn event_subscriptions_find_stored_decomposed_module_name() {
    let storage = Storage::open_in_memory().unwrap();
    storage.apply_schema_extensions(SCHEMA_EXTENSIONS).unwrap();
    let module = "CommonModule.И\u{306}од";
    storage
        .conn()
        .execute(
            "INSERT INTO event_subscriptions
             (repo, name, event, handler_module, handler_proc, sources_json)
             VALUES (?, 'Example', 'ПриЗаписи', ?, 'Handle', '[]')",
            params![REPO, module],
        )
        .unwrap();
    let pool = StoragePool::single(storage);
    for query in [module, "CommonModule.Йод", "йод", "и\u{306}од"] {
        let response = run_tool(
            &GetEventSubscriptionsTool,
            &pool,
            serde_json::json!({"repo": REPO, "handler_module": query, "event": "onwrite"}),
        )
        .await;
        assert_eq!(response["total"], 1, "{query}: {response}");
        assert_eq!(response["subscriptions"][0]["handler_module"], module);
    }
}

#[tokio::test]
async fn event_subscriptions_filters_ignore_case() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        for (name, event, module) in [
            ("ЗаписьАудита", "ПриЗаписи", "CommonModule.АудитСобытия"),
            (
                "ПроверкаОбмена",
                "ПередЗаписью",
                "CommonModule.ОбменДанными",
            ),
        ] {
            s.conn()
                .execute(
                    "INSERT INTO event_subscriptions \
                     (repo, name, event, handler_module, handler_proc, sources_json) \
                     VALUES (?, ?, ?, ?, 'Обработать', '[]')",
                    params![REPO, name, event, module],
                )
                .unwrap();
        }
    }
    for filter in [
        serde_json::json!({"event": "ПриЗаписи"}),
        serde_json::json!({"event": "призаписи"}),
        serde_json::json!({"event": "OnWrite"}),
        serde_json::json!({"event": "onwrite"}),
        serde_json::json!({"handler_module": "АудитСобытия"}),
        serde_json::json!({"handler_module": "аудитсобытия"}),
        serde_json::json!({"handler_module": "CommonModule.АудитСобытия"}),
        serde_json::json!({"handler_module": "commonmodule.АУДИТСОБЫТИЯ"}),
    ] {
        let mut args = filter.clone();
        args["repo"] = serde_json::json!(REPO);
        let res = run_tool(&GetEventSubscriptionsTool, &storage, args).await;
        assert_eq!(res["total"].as_u64(), Some(1), "{filter}: {res}");
        assert_eq!(
            res["subscriptions"][0]["name"].as_str(),
            Some("ЗаписьАудита"),
            "{filter}: {res}"
        );
    }
}

#[tokio::test]
async fn get_event_subscriptions_rejects_unknown_param() {
    let (_tmp, storage) = fresh_storage();
    let res = run_tool(
        &GetEventSubscriptionsTool,
        &storage,
        serde_json::json!({"repo": REPO, "object": "ЗаказКлиента"}),
    )
    .await;
    let err = res["error"].as_str().unwrap_or("");
    assert!(
        err.contains("object"),
        "ошибка называет неизвестный параметр: {}",
        err
    );
    assert!(
        res["hint"].as_str().unwrap_or("").contains("source"),
        "hint перечисляет допустимые фильтры"
    );
}

#[tokio::test]
async fn get_event_subscriptions_next_page_hint_keeps_limit() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        for i in 0..5 {
            s.conn()
                .execute(
                    "INSERT INTO event_subscriptions (repo, name, event, handler_module, handler_proc, sources_json) \
                     VALUES (?, ?, 'ПриЗаписи', 'Аудит', 'Проверить', '[]')",
                    params![REPO, format!("Sub{i}")],
                )
                .unwrap();
        }
    }
    let res = run_tool(
        &GetEventSubscriptionsTool,
        &storage,
        serde_json::json!({"repo": REPO, "limit": 2}),
    )
    .await;
    assert_eq!(res["count"].as_u64(), Some(2), "{res}");
    assert_eq!(res["total"].as_u64(), Some(5), "{res}");
    assert!(
        res["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("limit=2, offset=2)"),
        "следующая страница — того же размера: {res}"
    );
    let bounded = run_tool(
        &GetEventSubscriptionsTool,
        &storage,
        serde_json::json!({"repo": REPO, "limit": 2, "max_response_bytes": 2048}),
    )
    .await;
    assert!(
        bounded["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("limit=2, max_response_bytes=2048, offset="),
        "следующая страница сохраняет предел строк и бюджет ответа: {bounded}"
    );
}

// ── find_path_bsl ───────────────────────────────────────────────────────────

#[tokio::test]
async fn find_path_returns_direct_edge_when_exists() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, call_type) \
                 VALUES (?, 'A', 'B', 'direct')",
                params![REPO],
            )
            .unwrap();
    }
    let res = run_tool(
        &FindPathBslTool,
        &storage,
        serde_json::json!({"repo": REPO, "from": "A", "to": "B", "max_depth": 3}),
    )
    .await;
    assert_eq!(res["found"].as_bool(), Some(true));
    let path = res["path"].as_array().expect("path — массив");
    assert_eq!(path.len(), 1);
    assert_eq!(path[0]["caller"].as_str(), Some("A"));
    assert_eq!(path[0]["callee"].as_str(), Some("B"));
}

#[tokio::test]
async fn find_path_walks_two_hops() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, call_type) \
                 VALUES (?, 'A', 'B', 'direct'), (?, 'B', 'C', 'direct')",
                params![REPO, REPO],
            )
            .unwrap();
    }
    let res = run_tool(
        &FindPathBslTool,
        &storage,
        serde_json::json!({"repo": REPO, "from": "A", "to": "C", "max_depth": 3}),
    )
    .await;
    assert_eq!(
        res["found"].as_bool(),
        Some(true),
        "путь A→B→C должен находиться"
    );
    let path = res["path"].as_array().unwrap();
    assert_eq!(path.len(), 2);
    assert_eq!(
        res["from_key"].as_str(),
        Some("A"),
        "from_key — начало пути, а не промежуточный вызывающий"
    );
}

/// Голое имя разворачивается в несколько стартовых ключей: `from_key` должен
/// назвать тот, с которого реально начался найденный путь (регресс: отдавался
/// вызывающий последнего ребра).
#[tokio::test]
async fn find_path_from_key_is_start_of_found_path() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) VALUES \
                 (?1, 'm1.bsl::Старт', 'Икс', 'm1.bsl::Икс', 'direct'), \
                 (?1, 'm2.bsl::Старт', 'Промежуточная', 'm2.bsl::Промежуточная', 'direct'), \
                 (?1, 'm2.bsl::Промежуточная', 'Цель', 'm3.bsl::Цель', 'direct')",
                params![REPO],
            )
            .unwrap();
    }
    let res = run_tool(
        &FindPathBslTool,
        &storage,
        serde_json::json!({"repo": REPO, "from": "Старт", "to": "Цель", "max_depth": 3}),
    )
    .await;
    assert_eq!(res["found"].as_bool(), Some(true));
    assert_eq!(res["from_key"].as_str(), Some("m2.bsl::Старт"));
    let path = res["path"].as_array().unwrap();
    assert_eq!(path.len(), 2);
    assert_eq!(path[0]["caller"].as_str(), Some("m2.bsl::Старт"));
}

#[tokio::test]
async fn find_path_returns_not_found_when_no_path() {
    let (_tmp, storage) = fresh_storage();
    let res = run_tool(
        &FindPathBslTool,
        &storage,
        serde_json::json!({"repo": REPO, "from": "A", "to": "B"}),
    )
    .await;
    assert_eq!(res["found"].as_bool(), Some(false));
    assert!(res["path"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn find_path_respects_max_depth() {
    let (_tmp, storage) = fresh_storage();
    {
        // Цепочка A → B → C → D, max_depth=2 → не должен найти D (длина 3).
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, call_type) VALUES \
                 (?, 'A', 'B', 'direct'), (?, 'B', 'C', 'direct'), (?, 'C', 'D', 'direct')",
                params![REPO, REPO, REPO],
            )
            .unwrap();
    }
    let res_short = run_tool(
        &FindPathBslTool,
        &storage,
        serde_json::json!({"repo": REPO, "from": "A", "to": "D", "max_depth": 2}),
    )
    .await;
    assert_eq!(res_short["found"].as_bool(), Some(false));

    let res_full = run_tool(
        &FindPathBslTool,
        &storage,
        serde_json::json!({"repo": REPO, "from": "A", "to": "D", "max_depth": 3}),
    )
    .await;
    assert_eq!(res_full["found"].as_bool(), Some(true));
}

// ── search_terms (этап 5a) ────────────────────────────────────────────────

/// Хелпер: засеять `procedure_enrichment` тремя записями для тестов.
async fn seed_enrichment(storage: &Arc<StoragePool>) {
    let s = storage.get().await.unwrap();
    let conn = s.conn();
    for (proc_key, terms) in &[
        ("Расчёт.Старт", "запуск, инициализация, проведение"),
        (
            "Продажи.СоздатьЗаказ",
            "товары, склад, заказ клиента, скидки",
        ),
        ("Логирование.Записать", "журнал, аудит, ошибка, отладка"),
    ] {
        conn.execute(
            "INSERT INTO procedure_enrichment (repo, proc_key, terms, signature, updated_at) \
             VALUES (?, ?, ?, ?, ?)",
            params![
                REPO,
                proc_key,
                terms,
                "openai_compatible:claude-haiku-4.5",
                0i64
            ],
        )
        .unwrap();
    }
}

#[tokio::test]
async fn search_terms_multiword_rewritten_to_or() {
    // Многословный запрос без операторов — серверный OR-rewrite (фикс по
    // бенчу 2026-06-10: неявный AND давал 0 на коротких термах). Слова
    // «склад» и «журнал» лежат в РАЗНЫХ записях — AND дал бы 0, OR находит обе.
    let (_tmp, storage) = fresh_storage();
    seed_enrichment(&storage).await;

    let res = run_tool(
        &SearchTermsTool,
        &storage,
        serde_json::json!({"repo": REPO, "query": "склад журнал недостижимое"}),
    )
    .await;
    assert_eq!(
        res["fts_query"].as_str(),
        Some("\"склад\" OR \"журнал\" OR \"недостижимое\"")
    );
    let keys: Vec<&str> = res["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["proc_key"].as_str())
        .collect();
    assert_eq!(keys.len(), 2, "OR должен найти обе записи: {keys:?}");
    assert!(keys.contains(&"Продажи.СоздатьЗаказ"));
    assert!(keys.contains(&"Логирование.Записать"));

    // Ё в запросе сворачивается: «учёт» ищется как «учет».
    let res_yo = run_tool(
        &SearchTermsTool,
        &storage,
        serde_json::json!({"repo": REPO, "query": "учёт"}),
    )
    .await;
    assert_eq!(res_yo["fts_query"].as_str(), Some("\"учет\""));
}

#[tokio::test]
async fn search_terms_finds_by_simple_word() {
    let (_tmp, storage) = fresh_storage();
    seed_enrichment(&storage).await;

    let res = run_tool(
        &SearchTermsTool,
        &storage,
        serde_json::json!({"repo": REPO, "query": "склад"}),
    )
    .await;
    let results = res["results"].as_array().expect("results — массив");
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0]["proc_key"].as_str(),
        Some("Продажи.СоздатьЗаказ")
    );
    assert!(results[0]["terms"].as_str().unwrap().contains("склад"));
    assert!(results[0]["signature"].as_str().is_some());
    // BM25 ранжирование возвращает отрицательные числа (меньше = лучше).
    assert!(results[0]["score"].as_f64().is_some());
}

#[tokio::test]
async fn search_terms_supports_and_or() {
    let (_tmp, storage) = fresh_storage();
    seed_enrichment(&storage).await;

    // OR: «склад OR журнал» должно найти и Продажи, и Логирование.
    let res_or = run_tool(
        &SearchTermsTool,
        &storage,
        serde_json::json!({"repo": REPO, "query": "склад OR журнал"}),
    )
    .await;
    let or_keys: Vec<String> = res_or["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["proc_key"].as_str().map(String::from))
        .collect();
    assert_eq!(or_keys.len(), 2);
    assert!(or_keys.contains(&"Продажи.СоздатьЗаказ".to_string()));
    assert!(or_keys.contains(&"Логирование.Записать".to_string()));

    // AND: «товары AND склад» — только Продажи.
    let res_and = run_tool(
        &SearchTermsTool,
        &storage,
        serde_json::json!({"repo": REPO, "query": "товары AND склад"}),
    )
    .await;
    let and_results = res_and["results"].as_array().unwrap();
    assert_eq!(and_results.len(), 1);
    assert_eq!(
        and_results[0]["proc_key"].as_str(),
        Some("Продажи.СоздатьЗаказ")
    );
}

#[tokio::test]
async fn search_terms_returns_empty_for_unknown_word() {
    let (_tmp, storage) = fresh_storage();
    seed_enrichment(&storage).await;

    let res = run_tool(
        &SearchTermsTool,
        &storage,
        serde_json::json!({"repo": REPO, "query": "квантовая_телепортация"}),
    )
    .await;
    let results = res["results"].as_array().unwrap();
    assert!(
        results.is_empty(),
        "слово, которого нет в termах, не должно совпадать"
    );
}

#[tokio::test]
async fn search_terms_filters_by_repo() {
    // Запись в другой repo не должна находиться по нашему alias.
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO procedure_enrichment (repo, proc_key, terms, signature, updated_at) \
                 VALUES (?, ?, ?, ?, ?)",
                params!["other-repo", "X.Y", "складские, операции", "sig", 0i64],
            )
            .unwrap();
    }
    let res = run_tool(
        &SearchTermsTool,
        &storage,
        serde_json::json!({"repo": REPO, "query": "складские"}),
    )
    .await;
    let results = res["results"].as_array().unwrap();
    assert!(
        results.is_empty(),
        "запись из другого repo не должна находиться"
    );
}

#[tokio::test]
async fn search_terms_empty_query_returns_error() {
    let (_tmp, storage) = fresh_storage();
    let res = run_tool(
        &SearchTermsTool,
        &storage,
        serde_json::json!({"repo": REPO, "query": "   "}),
    )
    .await;
    assert!(
        res["error"].as_str().is_some(),
        "пустой query должен возвращать error"
    );
}

/// Ошибка в синтаксисе FTS — отказ, а не «0 совпадений». Испорченная строка
/// по-прежнему только считается: остальные отдаются.
#[tokio::test]
async fn search_terms_tells_rejected_query_from_unreadable_row() {
    let (_tmp, storage) = fresh_storage();
    seed_enrichment(&storage).await;
    let rejected = run_tool(
        &SearchTermsTool,
        &storage,
        serde_json::json!({"repo": REPO, "query": "\"заказ"}),
    )
    .await;
    assert!(
        rejected["error"]
            .as_str()
            .is_some_and(|e| e.contains("отвергнут")),
        "{rejected}"
    );
    assert!(rejected.get("results").is_none(), "{rejected}");

    storage
        .get()
        .await
        .unwrap()
        .conn()
        .execute(
            "UPDATE procedure_enrichment SET signature = x'00' \
             WHERE proc_key = 'Продажи.СоздатьЗаказ'",
            [],
        )
        .unwrap();
    let partial = run_tool(
        &SearchTermsTool,
        &storage,
        serde_json::json!({"repo": REPO, "query": "заказ OR журнал"}),
    )
    .await;
    assert_eq!(partial["rows_unreadable"], 1, "{partial}");
    assert_eq!(
        partial["results"].as_array().map(Vec::len),
        Some(1),
        "{partial}"
    );
}

#[tokio::test]
async fn search_terms_respects_limit() {
    let (_tmp, storage) = fresh_storage();
    seed_enrichment(&storage).await;
    // Все три записи содержат «и» в окончаниях, но точнее найдём по «проведение/заказ/журнал»:
    // «OR» через всё → 3 записи; ставим limit=2.
    let res = run_tool(
        &SearchTermsTool,
        &storage,
        serde_json::json!({"repo": REPO, "query": "проведение OR заказ OR журнал", "limit": 2}),
    )
    .await;
    let results = res["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
}

// ── Привязки обработчиков форм (declarative_callers) ──────────────────────
//
// Обработчик формы объявлен в модуле, но в коде его никто не вызывает —
// выполняет его платформа по записи в описании формы. `get_callers` без этого
// отдавал ноль рёбер, и ответ читался как «процедура нигде не используется».

/// Форма с одним обработчиком: модуль, описание и запись в `metadata_forms`.
async fn seed_form_with_handler(
    storage: &Arc<StoragePool>,
    owner_folder: &str,
    object: &str,
    form: &str,
    handler: &str,
) {
    let s = storage.get().await.unwrap();
    let conn = s.conn();
    let form_root = format!("base/{}/{}/Forms/{}", owner_folder, object, form);
    let module_path = format!("{}/Ext/Form/Module.bsl", form_root);
    let descriptor_path = format!("{}/Ext/Form.xml", form_root);
    for (path, lang) in [(&module_path, "bsl"), (&descriptor_path, "text")] {
        conn.execute(
            "INSERT INTO files (path, content_hash, language) VALUES (?, ?, ?)",
            params![path, "hash", lang],
        )
        .unwrap();
    }
    let file_id: i64 = conn
        .query_row(
            "SELECT id FROM files WHERE path = ?",
            params![&module_path],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO functions (file_id, name, line_start, line_end) VALUES (?, ?, ?, ?)",
        params![file_id, handler, 10, 20],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json) \
         VALUES (?, ?, ?, ?)",
        params![
            REPO,
            format!("{}.{}", owner_folder, object),
            form,
            serde_json::json!([{"event": "ПередЗаписьюНаСервере", "handler": handler}]).to_string()
        ],
    )
    .unwrap();
}

#[tokio::test]
async fn form_handler_binding_is_reported_as_caller() {
    let (_tmp, storage) = fresh_storage();
    seed_form_with_handler(
        &storage,
        "Catalogs",
        "Контрагенты",
        "ФормаЭлемента",
        "ПередЗаписью1",
    )
    .await;

    let s = storage.get().await.unwrap();
    let found = bsl_extension::form_bindings::form_bindings(&s, "ПередЗаписью1");
    assert_eq!(
        found.len(),
        1,
        "привязка обработчика должна находиться: {found:?}"
    );
    assert_eq!(found[0]["kind"].as_str(), Some("form_binding"));
    assert_eq!(found[0]["event"].as_str(), Some("ПередЗаписьюНаСервере"));
    assert_eq!(
        found[0]["path"].as_str(),
        Some("base/Catalogs/Контрагенты/Forms/ФормаЭлемента/Ext/Form.xml"),
        "путь описания нужен для сброса кэша по файлу"
    );
    assert!(
        found[0]["caller"]
            .as_str()
            .unwrap()
            .contains("ФормаЭлемента"),
        "в caller должна быть видна форма"
    );
}

/// Выгрузка в корне репозитория: путь начинается с `CommonForms/`, слева от
/// папки ничего нет. Общий модуль с тем же именем процедуры формой не считается.
#[tokio::test]
async fn common_form_handler_is_found_with_and_without_a_parent_folder() {
    for prefix in ["", "base/"] {
        let (_tmp, storage) = fresh_storage();
        let s = storage.get().await.unwrap();
        let conn = s.conn();
        for module in [
            "CommonForms/ФормаА/Ext/Form/Module.bsl",
            "CommonModules/CommonForms/Ext/Module.bsl",
        ] {
            conn.execute(
                "INSERT INTO files (path, content_hash, language) VALUES (?1, 'h', 'bsl')",
                params![format!("{prefix}{module}")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO functions (file_id, name, line_start, line_end) \
                 VALUES (?1, 'ПриОткрытииА', 1, 2)",
                params![conn.last_insert_rowid()],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json) \
             VALUES (?1, 'CommonForms.ФормаА', 'ФормаА', ?2)",
            params![
                REPO,
                serde_json::json!([{"event": "OnOpen", "handler": "ПриОткрытииА"}]).to_string()
            ],
        )
        .unwrap();

        let found = bsl_extension::form_bindings::form_bindings(&s, "ПриОткрытииА");
        assert_eq!(found.len(), 1, "{prefix:?}: {found:?}");
        assert_eq!(found[0]["kind"], "form_binding", "{prefix:?}: {found:?}");
    }
}

#[tokio::test]
async fn same_handler_name_in_other_form_is_not_mixed_in() {
    // Имена вроде «ПриОткрытии» встречаются в сотнях форм. Связь идёт по файлу
    // модуля, поэтому чужая форма с тем же именем обработчика подмешаться
    // не должна — иначе выдача полна ложных привязок.
    let (_tmp, storage) = fresh_storage();
    seed_form_with_handler(
        &storage,
        "Catalogs",
        "Контрагенты",
        "ФормаЭлемента",
        "ПриОткрытии",
    )
    .await;
    {
        // Вторая форма: запись в metadata_forms с тем же обработчиком есть,
        // а объявления процедуры в её модуле нет.
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json) \
                 VALUES (?, ?, ?, ?)",
                params![
                    REPO,
                    "Documents.Заказ",
                    "ФормаДокумента",
                    serde_json::json!([{"event": "ПриОткрытии", "handler": "ПриОткрытии"}])
                        .to_string()
                ],
            )
            .unwrap();
    }

    let s = storage.get().await.unwrap();
    let found = bsl_extension::form_bindings::form_bindings(&s, "ПриОткрытии");
    assert_eq!(found.len(), 1, "должна найтись ровно одна форма: {found:?}");
    assert!(
        found[0]["caller"].as_str().unwrap().contains("Контрагенты"),
        "найдена не та форма: {found:?}"
    );
}

#[tokio::test]
async fn shared_event_name_yields_one_record_pointing_at_get_form_handlers() {
    // Имя `ПриОткрытии` носят разные процедуры в разных формах, у каждой своя
    // привязка. Список из тысяч форм ничего не говорит о нужной процедуре,
    // поэтому вместо него — одна запись со счётом и готовым следующим вызовом.
    let (_tmp, storage) = fresh_storage();
    for n in 0..12 {
        seed_form_with_handler(
            &storage,
            "Catalogs",
            &format!("Объект{n}"),
            "ФормаЭлемента",
            "ПриОткрытии",
        )
        .await;
    }
    let s = storage.get().await.unwrap();
    let found = bsl_extension::form_bindings::form_bindings(&s, "ПриОткрытии");
    assert_eq!(found.len(), 1, "ожидаем одну сводную запись: {found:?}");
    assert_eq!(found[0]["kind"].as_str(), Some("form_binding_ambiguous"));
    let hint = found[0]["hint"].as_str().unwrap();
    assert!(
        hint.contains(
            "get_form_handlers(owner_full_name='Catalogs.Объект0', form_name='ФормаЭлемента')"
        ),
        "подсказка должна нести образец вызова: {hint}"
    );
}

#[tokio::test]
async fn same_name_in_form_modules_without_binding_is_not_reported() {
    // Одноимённые процедуры в модулях форм — ещё НЕ привязка: имя может просто
    // повторяться (в формах объявлена своя функция с именем функции общего
    // модуля). Утверждать «у каждой своя привязка», не сверившись с описанием
    // формы, нельзя — это выдача догадки за факт.
    let (_tmp, storage) = fresh_storage();
    let s = storage.get().await.unwrap();
    let conn = s.conn();
    for n in 0..4 {
        let module_path =
            format!("base/Catalogs/Объект{n}/Forms/ФормаЭлемента/Ext/Form/Module.bsl");
        conn.execute(
            "INSERT INTO files (path, content_hash, language) VALUES (?, ?, ?)",
            params![&module_path, "hash", "bsl"],
        )
        .unwrap();
        let file_id: i64 = conn
            .query_row(
                "SELECT id FROM files WHERE path = ?",
                params![&module_path],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO functions (file_id, name, line_start, line_end) VALUES (?, ?, ?, ?)",
            params![file_id, "ЗначениеРеквизитаОбъекта", 1, 5],
        )
        .unwrap();
        // Форма в индексе есть, но этой процедуры среди её обработчиков нет.
        conn.execute(
            "INSERT INTO metadata_forms (repo, owner_full_name, form_name, handlers_json) \
             VALUES (?, ?, ?, ?)",
            params![
                REPO,
                format!("Catalogs.Объект{n}"),
                "ФормаЭлемента",
                serde_json::json!([{"event": "ПриОткрытии", "handler": "ПриОткрытии"}]).to_string()
            ],
        )
        .unwrap();
    }
    let found = bsl_extension::form_bindings::form_bindings(&s, "ЗначениеРеквизитаОбъекта");
    assert!(
        found.is_empty(),
        "привязок нет — и говорить о них нельзя: {found:?}"
    );
}

#[tokio::test]
async fn ordinary_procedure_has_no_form_bindings() {
    // Процедура общего модуля к формам отношения не имеет — привязок нет,
    // и лишних запросов быть не должно.
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        let conn = s.conn();
        conn.execute(
            "INSERT INTO files (path, content_hash, language) VALUES (?, ?, ?)",
            params![
                "base/CommonModules/ОбщегоНазначения/Ext/Module.bsl",
                "hash",
                "bsl"
            ],
        )
        .unwrap();
        let file_id: i64 = conn
            .query_row("SELECT id FROM files LIMIT 1", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO functions (file_id, name, line_start, line_end) VALUES (?, ?, ?, ?)",
            params![file_id, "ЗначениеРеквизита", 1, 5],
        )
        .unwrap();
    }
    let s = storage.get().await.unwrap();
    assert!(bsl_extension::form_bindings::form_bindings(&s, "ЗначениеРеквизита").is_empty());
}

// ── query_call_sites ──────────────────────────────────────────────────────

/// Модули с вызовом метода платформы в цикле. Метод платформы в граф вызовов
/// не попадает, поэтому рёбер `proc_call_graph` нет — только строки `calls`.
async fn seed_platform_call_in_loop(storage: &Arc<StoragePool>, modules: usize) {
    let s = storage.get().await.unwrap();
    let content = "Процедура Тест()\n    Для Каждого Строка Из Таблица Цикл\n        \
                   ЗаписьЖурналаРегистрации(\"Событие\");\n    КонецЦикла;\nКонецПроцедуры";
    for i in 0..modules {
        let path = format!("CommonModules/Модуль{i:03}/Ext/Module.bsl");
        let conn = s.conn();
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
            "INSERT INTO calls (file_id, caller, callee, line) \
             VALUES (?1, 'Тест', 'ЗаписьЖурналаРегистрации', 3)",
            params![file_id],
        )
        .unwrap();
        s.upsert_file_content(file_id, content, 5 * 1024 * 1024)
            .unwrap();
    }
}

async fn run_query_call_sites(storage: &Arc<StoragePool>, args: Value) -> Value {
    let ctx = ToolContext {
        repo: REPO,
        root_path: None,
        language: Some("bsl"),
        storage,
    };
    QueryCallSitesTool.execute(args, ctx).await
}

/// Вызов метода платформы в цикле находится по одному `callee`, без `path`.
#[tokio::test]
async fn query_call_sites_finds_platform_method_without_graph_edges() {
    let (_tmp, storage) = fresh_storage();
    seed_platform_call_in_loop(&storage, 1).await;
    let res = run_query_call_sites(
        &storage,
        serde_json::json!({"callee": "ЗаписьЖурналаРегистрации", "in_loop": true}),
    )
    .await;
    assert_eq!(res["files_candidates"], 1, "{res}");
    assert_eq!(res["count"], 1, "{res}");
    assert_eq!(res["calls"][0]["in_loop"], true, "{res}");
    assert!(res.get("candidates_truncated").is_none(), "{res}");
}

/// Путь, которого нет ни в индексе, ни на диске: отказ, а не «вызовов нет».
#[tokio::test]
async fn query_call_sites_refuses_unknown_path() {
    let (_tmp, storage) = fresh_storage();
    seed_platform_call_in_loop(&storage, 1).await;
    let res = run_query_call_sites(
        &storage,
        serde_json::json!({"path": "CommonModules/НетТакого/Ext/Module.bsl"}),
    )
    .await;
    let error = res["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("CommonModules/НетТакого/Ext/Module.bsl"),
        "{res}"
    );
    assert!(res.get("calls").is_none(), "{res}");
}

#[tokio::test]
async fn query_call_sites_matches_expression_method_by_short_name() {
    let (_tmp, storage) = fresh_storage();
    let s = storage.get().await.unwrap();
    let conn = s.conn();
    conn.execute(
        "INSERT INTO files (path, content_hash, language) VALUES ('Example.bsl', 'h', 'bsl')",
        [],
    )
    .unwrap();
    let file_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO calls (file_id, caller, callee, line) VALUES (?1, 'Тест', '().Выбрать', 2)",
        params![file_id],
    )
    .unwrap();
    s.upsert_file_content(
        file_id,
        "Процедура Тест()\nЗапрос.Выполнить().Выбрать();\nКонецПроцедуры",
        5 * 1024 * 1024,
    )
    .unwrap();
    drop(s);
    for callee in ["Выбрать", "().Выбрать"] {
        let res = run_query_call_sites(&storage, serde_json::json!({"callee": callee})).await;
        assert_eq!(res["files_candidates"], 1, "{res}");
        assert_eq!(res["count"], 1, "{res}");
        assert_eq!(res["calls"][0]["callee"], "().Выбрать", "{res}");
    }
}

#[tokio::test]
async fn query_call_sites_finds_calls_in_modules_missing_from_partial_graph() {
    let (_tmp, storage) = fresh_storage();
    seed_platform_call_in_loop(&storage, 2).await;
    let first = "CommonModules/Модуль000/Ext/Module.bsl";
    let second = "CommonModules/Модуль001/Ext/Module.bsl";
    storage
        .get()
        .await
        .unwrap()
        .conn()
        .execute(
            "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, call_type) \
             VALUES (?1, ?2, 'ЗаписьЖурналаРегистрации', 'direct')",
            params![REPO, format!("{first}::Тест")],
        )
        .unwrap();

    let res = run_query_call_sites(
        &storage,
        serde_json::json!({"callee": "ЗаписьЖурналаРегистрации", "in_loop": true}),
    )
    .await;
    assert_eq!(res["files_candidates"], 2, "{res}");
    assert_eq!(res["files_scanned"], 2, "{res}");
    assert_eq!(res["count"], 2, "{res}");
    assert_eq!(res["calls"][0]["path"], first, "{res}");
    assert_eq!(res["calls"][1]["path"], second, "{res}");
}

/// Глубина больше 255 не превращается в маленькую.
#[tokio::test]
async fn query_call_sites_does_not_wrap_min_depth() {
    let (_tmp, storage) = fresh_storage();
    seed_platform_call_in_loop(&storage, 1).await;
    for (min_depth, count) in [(0, 1), (1, 1), (255, 0), (256, 0), (257, 0)] {
        let res = run_query_call_sites(
            &storage,
            serde_json::json!({"callee": "ЗаписьЖурналаРегистрации", "min_depth": min_depth}),
        )
        .await;
        assert_eq!(res["count"], count, "min_depth={min_depth}: {res}");
    }
}

/// Кандидатов больше потолка разбора — ответ обязан это сказать.
#[tokio::test]
async fn query_call_sites_reports_candidates_over_limit() {
    let (_tmp, storage) = fresh_storage();
    seed_platform_call_in_loop(&storage, 60).await;
    let res = run_query_call_sites(
        &storage,
        serde_json::json!({"callee": "ЗаписьЖурналаРегистрации", "limit": 500}),
    )
    .await;
    assert_eq!(
        res["files_candidates"], 60,
        "полное число кандидатов: {res}"
    );
    assert_eq!(res["files_scanned"], 50, "{res}");
    assert_eq!(res["candidates_truncated"], true, "{res}");
    assert!(res["hint"].is_string(), "{res}");
}

// ── #128: существование концов пути и имён в правах ─────────────────────────

/// Объявить процедуры `name` в модуле `path` (таблицы ядра `files`/`functions`).
fn seed_functions(conn: &rusqlite::Connection, path: &str, names: &[&str]) {
    conn.execute(
        "INSERT OR IGNORE INTO files (path, content_hash, language) VALUES (?1, '', 'bsl')",
        params![path],
    )
    .unwrap();
    for name in names {
        conn.execute(
            "INSERT INTO functions (file_id, name) \
             SELECT id, ?2 FROM files WHERE path = ?1",
            params![path, name],
        )
        .unwrap();
    }
}

#[tokio::test]
async fn find_path_bsl_tells_unknown_ends_from_missing_path() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        let conn = s.conn();
        conn.execute(
            "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) VALUES \
             (?1, 'm.bsl::А', 'Б', 'm.bsl::Б', 'direct'), \
             (?1, 'm.bsl::Б', 'Сообщить', NULL, 'direct')",
            params![REPO],
        )
        .unwrap();
        seed_functions(conn, "m.bsl", &["А", "Б", "Лист"]);
    }
    let call = |from: &str, to: &str, depth: i64| serde_json::json!({"repo": REPO, "from": from, "to": to, "max_depth": depth});
    // Положительный контроль: путь до неразрешённого платформенного вызова.
    let ok = run_tool(&FindPathBslTool, &storage, call("А", "Сообщить", 3)).await;
    assert_eq!(ok["found"].as_bool(), Some(true), "{ok}");
    assert_eq!(ok["from_found"].as_bool(), Some(true), "{ok}");
    assert_eq!(ok["to_found"].as_bool(), Some(true), "{ok}");
    // Валидная цель за max_depth: обе точки известны, совет про глубину остаётся.
    let short = run_tool(&FindPathBslTool, &storage, call("А", "Сообщить", 1)).await;
    assert_eq!(short["found"].as_bool(), Some(false), "{short}");
    assert_eq!(short["to_found"].as_bool(), Some(true), "{short}");
    assert_eq!(
        short["to_check"]["defined"].as_bool(),
        Some(false),
        "{short}"
    );
    assert_eq!(
        short["to_check"]["in_graph"].as_bool(),
        Some(true),
        "{short}"
    );
    assert!(
        short["hint"].as_str().unwrap().contains("max_depth"),
        "{short}"
    );
    // Неизвестная цель: обход не запускается, увеличить глубину не советуем.
    let typo = run_tool(&FindPathBslTool, &storage, call("А", "Опечатка", 3)).await;
    assert_eq!(typo["found"].as_bool(), Some(false), "{typo}");
    assert_eq!(typo["from_found"].as_bool(), Some(true), "{typo}");
    assert_eq!(typo["to_found"].as_bool(), Some(false), "{typo}");
    assert!(
        typo["hint"].as_str().unwrap().contains("ни при какой"),
        "{typo}"
    );
    assert!(typo.get("visited_nodes").is_none(), "{typo}");
    // Неизвестное начало по полному ключу.
    let from = run_tool(&FindPathBslTool, &storage, call("m.bsl::Нет", "Б", 3)).await;
    assert_eq!(from["from_found"].as_bool(), Some(false), "{from}");
    assert_eq!(from["to_found"].as_bool(), Some(true), "{from}");
    // Процедура определена, но исходящих вызовов нет — не ошибка имени.
    let leaf = run_tool(&FindPathBslTool, &storage, call("Лист", "Б", 3)).await;
    assert_eq!(leaf["found"].as_bool(), Some(false), "{leaf}");
    assert_eq!(leaf["from_found"].as_bool(), Some(true), "{leaf}");
    assert_eq!(
        leaf["from_check"]["defined"].as_bool(),
        Some(true),
        "{leaf}"
    );
    assert_eq!(
        leaf["from_check"]["in_graph"].as_bool(),
        Some(false),
        "{leaf}"
    );
    assert!(
        leaf["hint"].as_str().unwrap().contains("исходящих вызовов"),
        "{leaf}"
    );
    // Две существующие точки без пути.
    let none = run_tool(&FindPathBslTool, &storage, call("Б", "А", 3)).await;
    assert_eq!(none["found"].as_bool(), Some(false), "{none}");
    assert_eq!(none["from_found"].as_bool(), Some(true), "{none}");
    assert_eq!(none["to_found"].as_bool(), Some(true), "{none}");
    // Неоднозначное короткое имя: число определений видно.
    {
        let s = storage.get().await.unwrap();
        seed_functions(s.conn(), "other.bsl", &["Б"]);
    }
    let twins = run_tool(&FindPathBslTool, &storage, call("Б", "А", 3)).await;
    assert_eq!(
        twins["from_check"]["definitions"].as_i64(),
        Some(2),
        "{twins}"
    );
}

/// Имена 1С не различают регистр: концы пути находятся в любом написании.
#[tokio::test]
async fn find_path_bsl_ignores_case_of_names() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        let conn = s.conn();
        conn.execute(
            "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) VALUES \
             (?1, 'm.bsl::Верх', 'Середина', 'm.bsl::Середина', 'direct'), \
             (?1, 'm.bsl::Середина', 'Общий.НИЗ', 'n.bsl::Низ', 'direct')",
            params![REPO],
        )
        .unwrap();
        seed_functions(conn, "m.bsl", &["Верх", "Середина"]);
        seed_functions(conn, "n.bsl", &["Низ"]);
    }
    let call = |from: &str, to: &str| serde_json::json!({"repo": REPO, "from": from, "to": to, "max_depth": 3});
    for (from, to) in [
        ("Верх", "Низ"),
        ("верх", "НИЗ"),
        ("m.bsl::ВЕРХ", "n.bsl::низ"),
    ] {
        let res = run_tool(&FindPathBslTool, &storage, call(from, to)).await;
        assert_eq!(res["found"].as_bool(), Some(true), "{from} -> {to}: {res}");
        assert_eq!(res["from_key"], "m.bsl::Верх", "{from} -> {to}: {res}");
        assert_eq!(res["path"].as_array().unwrap().len(), 2, "{res}");
    }
    // Процедура есть, но в другом модуле.
    let res = run_tool(&FindPathBslTool, &storage, call("n.bsl::верх", "низ")).await;
    assert_eq!(res["from_found"].as_bool(), Some(false), "{res}");
    assert_eq!(res["to_found"].as_bool(), Some(true), "{res}");
}

/// Короткое имя процедуры с `_` сравнивается с окончанием ключа буквально:
/// в SQL LIKE знак `_` — подстановка любого символа.
#[tokio::test]
async fn find_path_bsl_matches_underscore_in_short_name_literally() {
    let (_tmp, storage) = fresh_storage();
    {
        let s = storage.get().await.unwrap();
        let conn = s.conn();
        conn.execute(
            "INSERT INTO proc_call_graph (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) VALUES \
             (?1, 'm.bsl::ПервыйХВызов', 'Внешний.ЦельХИмя', 'other.bsl::ЦельХИмя', 'direct'), \
             (?1, 'm.bsl::Второй_Вызов', 'Внешний.Цель_Имя', 'other.bsl::Цель_Имя', 'direct')",
            params![REPO],
        )
        .unwrap();
    }
    let call = |from: &str, to: &str| serde_json::json!({"repo": REPO, "from": from, "to": to, "max_depth": 2});
    // Цель без определения: `Цель_Имя` не совпадает с `ЦельХИмя`.
    let res = run_tool(&FindPathBslTool, &storage, call("ПервыйХВызов", "Цель_Имя")).await;
    assert_eq!(res["found"].as_bool(), Some(false), "{res}");
    assert_eq!(
        res["to_found"].as_bool(),
        Some(true),
        "цель есть у второго ребра: {res}"
    );
    // Начало без определения: `Первый_Вызов` не разворачивается в `ПервыйХВызов`.
    let res = run_tool(&FindPathBslTool, &storage, call("Первый_Вызов", "ЦельХИмя")).await;
    assert_eq!(res["from_found"].as_bool(), Some(false), "{res}");
    assert_eq!(res["found"].as_bool(), Some(false), "{res}");
    // Цель, которой нет буквально, — неизвестна, хотя LIKE совпал бы.
    let res = run_tool(&FindPathBslTool, &storage, call("Второй_Вызов", "Цель_Им_")).await;
    assert_eq!(res["to_found"].as_bool(), Some(false), "{res}");
    // Контроль: буквальные имена с `_` и без него находят свои пути.
    let res = run_tool(&FindPathBslTool, &storage, call("Второй_Вызов", "Цель_Имя")).await;
    assert_eq!(res["found"].as_bool(), Some(true), "{res}");
    assert_eq!(res["path"][0]["callee_key"], "other.bsl::Цель_Имя", "{res}");
    let res = run_tool(&FindPathBslTool, &storage, call("ПервыйХВызов", "ЦельХИмя")).await;
    assert_eq!(res["found"].as_bool(), Some(true), "{res}");
}

#[tokio::test]
async fn find_data_path_tells_unknown_ends_from_missing_path() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    {
        let s = storage.get().await.unwrap();
        s.conn()
            .execute(
                "INSERT INTO data_links \
                 (repo, from_object, from_path, to_object, link_kind, to_object_key) \
                 VALUES (?, 'Catalog.Организации', 'Сумма', '*DefinedType.Сумма', 'attr', \
                 '*definedtype.сумма')",
                params![REPO],
            )
            .unwrap();
    }
    let call = |from: &str, to: &str, depth: i64| serde_json::json!({"repo": REPO, "from": from, "to": to, "max_depth": depth});
    // Обобщённый узел платформы без рёбер в этой конфигурации — не опечатка;
    // похожее имя и несуществующий определяемый тип — опечатка.
    for (to, known) in [
        ("*CatalogRef", true),
        ("*AnyRef", true),
        ("*AnyIBRef", true),
        ("*Multiple", true),
        ("*ChartOfCharacteristicTypesRef", true),
        ("*CatalogReff", false),
        ("*InformationRegisterRef", false),
        ("*DefinedType.НетТакого", false),
    ] {
        let res = run_tool(
            &FindDataPathTool,
            &storage,
            call("Document.РеализацияТоваров", to, 2),
        )
        .await;
        assert_eq!(res["found"].as_bool(), Some(false), "{to}: {res}");
        assert_eq!(res["from_found"].as_bool(), Some(true), "{to}: {res}");
        assert_eq!(res["to_found"].as_bool(), Some(known), "{to}: {res}");
    }
    let generic_from = run_tool(
        &FindDataPathTool,
        &storage,
        call("*DocumentRef", "Catalog.Организации", 2),
    )
    .await;
    assert_eq!(
        generic_from["from_found"].as_bool(),
        Some(true),
        "{generic_from}"
    );
    // Опечатка в цели: обход не выполняется, совета про глубину нет.
    let typo = run_tool(
        &FindDataPathTool,
        &storage,
        call("Document.РеализацияТоваров", "Catalog.Организациии", 1),
    )
    .await;
    assert_eq!(typo["found"].as_bool(), Some(false), "{typo}");
    assert_eq!(typo["from_found"].as_bool(), Some(true), "{typo}");
    assert_eq!(typo["to_found"].as_bool(), Some(false), "{typo}");
    assert!(
        !typo["hint"].as_str().unwrap().contains("Глубже"),
        "совета увеличить max_depth нет: {typo}"
    );
    assert_eq!(
        typo["to_did_you_mean"][0].as_str(),
        Some("Catalog.Организации"),
        "{typo}"
    );
    assert!(
        typo["hint"].as_str().unwrap().contains("ни при какой"),
        "{typo}"
    );
    // Узел со звёздочкой вне перечня — известен графу.
    let star = run_tool(
        &FindDataPathTool,
        &storage,
        call("Document.РеализацияТоваров", "*DefinedType.Сумма", 2),
    )
    .await;
    assert_eq!(star["found"].as_bool(), Some(true), "{star}");
    assert_eq!(star["to_found"].as_bool(), Some(true), "{star}");
    // Две существующие точки без пути.
    let none = run_tool(
        &FindDataPathTool,
        &storage,
        call("Catalog.Организации", "Document.РеализацияТоваров", 4),
    )
    .await;
    assert_eq!(none["found"].as_bool(), Some(false), "{none}");
    assert_eq!(none["from_found"].as_bool(), Some(true), "{none}");
    assert_eq!(none["to_found"].as_bool(), Some(true), "{none}");
    // Валидная цель за max_depth: признак обрыва и подсказка с глубиной.
    let deep = run_tool(
        &FindDataPathTool,
        &storage,
        call("Document.РеализацияТоваров", "*DefinedType.Сумма", 1),
    )
    .await;
    assert_eq!(deep["found"].as_bool(), Some(false), "{deep}");
    assert_eq!(deep["to_found"].as_bool(), Some(true), "{deep}");
    assert_eq!(deep["depth_exhausted"].as_bool(), Some(true), "{deep}");
}

#[tokio::test]
async fn role_rights_mark_unknown_object_and_role() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    {
        let s = storage.get().await.unwrap();
        s.set_data_version(Storage::INDEX_DATA_VERSION).unwrap();
        let conn = s.conn();
        conn.execute(
            "INSERT INTO metadata_objects (repo, full_name, meta_type, name) \
             VALUES (?, 'Role.БазовыеПрава', 'Role', 'БазовыеПрава')",
            params![REPO],
        )
        .unwrap();
        bsl_extension::schema::backfill_metadata_object_keys(conn).unwrap();
        conn.execute(
            "UPDATE metadata_objects SET attributes_json = ?2 \
             WHERE repo = ?1 AND full_name = 'Catalog.Организации'",
            params![
                REPO,
                r#"{"attributes":[{"name":"ИНН"},{"name":"КПП"}],
                    "tabular_sections":[{"name":"КонтактнаяИнформация",
                        "attributes":[{"name":"Вид"}]}]}"#
            ],
        )
        .unwrap();
        let attribute = "Catalog.Организации.Attribute.ИНН";
        conn.execute(
            "INSERT INTO role_rights (repo, role_name, object_name, right_name, object_name_key) \
             VALUES (?, 'БазовыеПрава', ?, 'View', ?)",
            params![REPO, attribute, attribute.to_lowercase()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO role_rights_flags VALUES (?, 'ПолныеПрава', 1, 1, 0)",
            params![REPO],
        )
        .unwrap();
    }
    let rights = |args: Value| run_tool(&GetRoleRightsTool, &storage, args);
    // Опечатка в объекте: признак, похожие имена, без прав по умолчанию.
    let typo = rights(serde_json::json!({"repo": REPO, "object": "Catalog.Организациии"})).await;
    assert_eq!(
        typo["rights_details_indexed"].as_bool(),
        Some(true),
        "{typo}"
    );
    assert_eq!(typo["object_found"].as_bool(), Some(false), "{typo}");
    assert!(
        typo.get("roles_with_new_object_defaults").is_none(),
        "{typo}"
    );
    assert_eq!(
        typo["did_you_mean"][0].as_str(),
        Some("Catalog.Организации"),
        "{typo}"
    );
    // Известный объект без явных прав: найден, права по умолчанию показаны.
    let known = rights(serde_json::json!({"repo": REPO, "object": "Catalog.Организации"})).await;
    assert_eq!(known["object_found"].as_bool(), Some(true), "{known}");
    assert_eq!(
        known["roles_with_new_object_defaults"],
        serde_json::json!(["ПолныеПрава"]),
        "{known}"
    );
    // Реквизит вне перечня, но с правами — не ошибка имени.
    let attr = rights(serde_json::json!({
        "repo": REPO, "object": "Catalog.Организации.Attribute.ИНН"
    }))
    .await;
    assert_eq!(attr["object_found"].as_bool(), Some(true), "{attr}");
    assert_eq!(attr["roles_count"].as_u64(), Some(1), "{attr}");
    // Существующий реквизит известного владельца без явных прав: найден по
    // владельцу, явных прав ноль.
    for object in [
        "Catalog.Организации.Attribute.КПП",
        "Справочник.Организации.Реквизит.кпп",
        "Catalog.Организации.TabularSection.КонтактнаяИнформация.Attribute.Вид",
        "Catalog.Организации.TabularSection.КонтактнаяИнформация",
    ] {
        let member = rights(serde_json::json!({"repo": REPO, "object": object})).await;
        assert_eq!(member["object_found"].as_bool(), Some(true), "{member}");
        assert_eq!(member["roles_count"].as_u64(), Some(0), "{member}");
        assert!(member.get("owner_found").is_none(), "{member}");
        assert!(member.get("did_you_mean").is_none(), "{member}");
    }
    // Владелец есть, такого реквизита нет: неизвестное имя.
    let missing = rights(serde_json::json!({
        "repo": REPO, "object": "Catalog.Организации.Attribute.Нет"
    }))
    .await;
    assert_eq!(missing["object_found"].as_bool(), Some(false), "{missing}");
    assert_eq!(missing["owner_found"].as_bool(), Some(true), "{missing}");
    assert!(
        missing.get("roles_with_new_object_defaults").is_none(),
        "{missing}"
    );
    // Реквизит табличной части проверяется в своей табличной части.
    let nested = rights(serde_json::json!({
        "repo": REPO,
        "object": "Catalog.Организации.TabularSection.КонтактнаяИнформация.Attribute.КПП"
    }))
    .await;
    assert_eq!(nested["object_found"].as_bool(), Some(false), "{nested}");
    // Неизвестный владелец: ролей по умолчанию нет.
    let orphan = rights(serde_json::json!({
        "repo": REPO, "object": "Catalog.НетТакого.Attribute.КПП"
    }))
    .await;
    assert_eq!(orphan["object_found"].as_bool(), Some(false), "{orphan}");
    assert_eq!(orphan["owner_found"].as_bool(), Some(false), "{orphan}");
    assert_eq!(orphan["roles_count"].as_u64(), Some(0), "{orphan}");
    assert!(
        orphan.get("roles_with_new_object_defaults").is_none(),
        "{orphan}"
    );
    // Неизвестная роль и известная роль.
    let role = rights(serde_json::json!({"repo": REPO, "role": "БазовыеПраваа"})).await;
    assert_eq!(role["role_found"].as_bool(), Some(false), "{role}");
    assert_eq!(
        role["role_did_you_mean"][0].as_str(),
        Some("БазовыеПрава"),
        "{role}"
    );
    let role = rights(serde_json::json!({"repo": REPO, "role": "БазовыеПрава"})).await;
    assert_eq!(role["role_found"].as_bool(), Some(true), "{role}");
    assert_eq!(role["objects_count"].as_u64(), Some(1), "{role}");
}

/// #126/#127 через инструмент: вложенные схемы со своими наборами и
/// секциями, цели вне перечня — отдельно со статусом.
#[tokio::test]
async fn get_dcs_schema_returns_nested_schemas_and_unconfirmed_reads() {
    let (_tmp, storage) = fresh_storage();
    seed_case_fixture(&storage).await;
    {
        let s = storage.get().await.unwrap();
        let conn = s.conn();
        conn.execute(
            "INSERT INTO dcs_schemas (repo, template_full_name, owner_full_name, data_sets_json, \
             parameters_json, data_sets_count, parameters_count, nested_schemas_json) \
             VALUES (?1, 'Report.Отчет.Template.Схема', 'Report.Отчет', '[]', \
             '[{\"name\":\"Корень\"}]', 0, 1, ?2)",
            params![
                REPO,
                r#"[{"name":"Первая","schema":{"templates_count":0,"parameters":[{"name":"П1"}]}},
                    {"name":"Вторая","schema":{"templates_count":0}}]"#
            ],
        )
        .unwrap();
        for (name, nested, query) in [
            ("НаборДанных1", "Первая", "ВЫБРАТЬ 1"),
            ("НаборДанных1", "Вторая", "ВЫБРАТЬ 2"),
        ] {
            conn.execute(
                "INSERT INTO dcs_datasets (repo, template_full_name, data_set_name, query_text, \
                 nested_schema) VALUES (?, 'Report.Отчет.Template.Схема', ?, ?, ?)",
                params![REPO, name, query, nested],
            )
            .unwrap();
        }
        for (path, to) in [
            ("Схема.Первая.НаборДанных1", "Catalog.Организации"),
            ("Схема.Вторая.НаборДанных1", "ChartOfAccounts.DeletionMark"),
        ] {
            conn.execute(
                "INSERT INTO data_links (repo, from_object, from_path, to_object, link_kind, \
                 to_object_key) VALUES (?, 'Report.Отчет', ?, ?, 'dcs_query', ?)",
                params![REPO, path, to, to.to_lowercase()],
            )
            .unwrap();
        }
    }
    let res = run_tool(
        &GetDcsSchemaTool,
        &storage,
        serde_json::json!({"repo": REPO, "full_name": "Report.Отчет.Template.Схема"}),
    )
    .await;
    let schema = &res["schemas"][0];
    assert_eq!(schema["data_sets"], serde_json::json!([]), "{res}");
    assert_eq!(schema["parameters"][0]["name"], "Корень", "{res}");
    assert_eq!(schema["nested_schemas_count"].as_u64(), Some(2), "{res}");
    let nested = &schema["nested_schemas"];
    assert_eq!(nested[0]["path"], "Первая", "{res}");
    assert_eq!(nested[0]["data_sets"][0]["query"], "ВЫБРАТЬ 1", "{res}");
    assert_eq!(nested[0]["parameters"][0]["name"], "П1", "{res}");
    assert_eq!(nested[1]["data_sets"][0]["query"], "ВЫБРАТЬ 2", "{res}");
    assert_eq!(nested[1]["parameters"], serde_json::json!([]), "{res}");
    assert_eq!(
        schema["reads"],
        serde_json::json!(["Catalog.Организации"]),
        "{res}"
    );
    assert_eq!(
        schema["reads_unconfirmed"],
        serde_json::json!([{
            "object": "ChartOfAccounts.DeletionMark", "status": "standard_attribute_name"
        }]),
        "{res}"
    );
}
