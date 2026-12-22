use bsl_extension::{
    index_extras::run_index_extras, schema::SCHEMA_EXTENSIONS, tools::GetEventSubscriptionsTool,
};
use code_index_core::{
    extension::{IndexTool, ToolContext},
    storage::{Storage, StoragePool},
};
use serde_json::{json, Value};
use std::{path::Path, sync::Arc};

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn fixture() -> (tempfile::TempDir, Arc<StoragePool>) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    for owner in ["src/cf", "src/cfe/Feature"] {
        write(
            &root.join(owner).join("Configuration.xml"),
            r#"<MetaDataObject><Configuration><ChildObjects><Document>Заказ</Document><Constant>Параметр</Constant></ChildObjects></Configuration></MetaDataObject>"#,
        );
    }
    for (owner, name, source) in [
        (
            "src/cf",
            "Exact",
            "<v8:Type>cfg:DocumentObject.Заказ</v8:Type>",
        ),
        (
            "src/cfe/Feature",
            "Exact",
            "<v8:Type>cfg:DocumentObject.Заказ</v8:Type>",
        ),
        (
            "src/cf",
            "Manager",
            "<v8:Type>cfg:DocumentManager.Заказ</v8:Type>",
        ),
        (
            "src/cf",
            "Set",
            "<v8:TypeSet>cfg:DocumentObject</v8:TypeSet>",
        ),
        (
            "src/cf",
            "UniversalManager",
            "<v8:Type>cfg:DocumentManager</v8:Type>",
        ),
        (
            "src/cf",
            "Constant",
            "<v8:TypeSet>cfg:ConstantValueManager</v8:TypeSet>",
        ),
        (
            "src/cf",
            "Recalculation",
            "<v8:TypeSet>cfg:RecalculationRecordSet</v8:TypeSet>",
        ),
        (
            "src/cf",
            "Reference",
            "<v8:Type>cfg:DocumentRef.Заказ</v8:Type>",
        ),
        (
            "src/cf",
            "RecordSet",
            "<v8:Type>cfg:InformationRegisterRecordSet.Регистр</v8:Type>",
        ),
        (
            "src/cf",
            "Defined",
            "<v8:TypeSet>cfg:DefinedType.Outer</v8:TypeSet>",
        ),
        (
            "src/cfe/Feature",
            "Scoped",
            "<v8:TypeSet>cfg:DefinedType.Inner</v8:TypeSet>",
        ),
        (
            "src/cf",
            "WrongKind",
            "<v8:TypeSet>cfg:CatalogObject</v8:TypeSet>",
        ),
    ] {
        write(
            &root
                .join(owner)
                .join(format!("EventSubscriptions/{name}.xml")),
            &format!(
                r#"<MetaDataObject xmlns:v8="urn:v8"><EventSubscription><Properties>
            <Name>{name}</Name><Source>{source}</Source><Event>BeforeWrite</Event><Handler>M.{name}</Handler>
            </Properties></EventSubscription></MetaDataObject>"#
            ),
        );
    }
    for (owner, name, types) in [
        (
            "src/cf",
            "Outer",
            "<v8:TypeSet>cfg:DefinedType.Inner</v8:TypeSet>",
        ),
        (
            "src/cf",
            "Inner",
            "<v8:Type>cfg:DocumentObject.Заказ</v8:Type>",
        ),
        (
            "src/cfe/Feature",
            "Inner",
            "<v8:Type>cfg:DocumentObject.Другой</v8:Type>",
        ),
    ] {
        write(
            &root.join(owner).join(format!("DefinedTypes/{name}.xml")),
            &format!(
                r#"<MetaDataObject xmlns:v8="urn:v8"><DefinedType><Properties><Name>{name}</Name><Type>{types}</Type></Properties></DefinedType></MetaDataObject>"#
            ),
        );
    }
    let mut storage = Storage::open_file(&tmp.path().join("test.db")).unwrap();
    storage.apply_schema_extensions(SCHEMA_EXTENSIONS).unwrap();
    run_index_extras(&root, &mut storage).unwrap();
    storage
        .conn()
        .execute(
            "INSERT OR REPLACE INTO index_state(key,value) VALUES('index_data_version',?1)",
            [code_index_core::storage::schema::INDEX_DATA_VERSION.to_string()],
        )
        .unwrap();
    (tmp, StoragePool::single(storage))
}

async fn query(storage: &Arc<StoragePool>, args: Value) -> Value {
    GetEventSubscriptionsTool
        .execute(
            args,
            ToolContext {
                repo: "default",
                root_path: None,
                language: Some("bsl"),
                storage,
            },
        )
        .await["result"]
        .clone()
}

#[tokio::test]
async fn subscriptions_match_sets_nested_defined_types_managers_and_scoped_extensions() {
    let (_tmp, pool) = fixture();
    let result = query(
        &pool,
        json!({"repo":"default","source":"Document.Заказ","limit":100}),
    )
    .await;
    assert_eq!(result["total"], 6, "{result}");
    assert_eq!(result["complete"], true, "{result}");
    let rows = result["subscriptions"].as_array().unwrap();
    assert_eq!(
        rows.iter().filter(|r| r["matched_via"] == "exact").count(),
        3
    );
    assert_eq!(
        rows.iter()
            .filter(|r| r["matched_via"] == "type_set")
            .count(),
        2
    );
    assert_eq!(
        rows.iter()
            .filter(|r| r["matched_via"] == "defined_type")
            .count(),
        1
    );
    assert_eq!(
        rows.iter().filter(|r| r.get("extension").is_some()).count(),
        1
    );
    assert!(rows
        .iter()
        .all(|r| r["name"] != "Scoped" && r["name"] != "WrongKind"));
    let short = query(&pool, json!({"repo":"default","source":"заказ"})).await;
    assert_eq!(short["total"], 6, "{short}");
    let ru = query(
        &pool,
        json!({"repo":"default","source":"Документ.заказ","limit":2}),
    )
    .await;
    assert_eq!(ru["total"], 6);
    assert_eq!(ru["count"], 2);
    assert_eq!(ru["truncated"], true);
    let exact = query(
        &pool,
        json!({"repo":"default","source":"Document.Заказ","exact_only":true}),
    )
    .await;
    assert_eq!(exact["total"], 3);
    let manager = query(
        &pool,
        json!({"repo":"default","source":"DocumentManager.Заказ"}),
    )
    .await;
    assert_eq!(manager["total"], 2);
    let recordset = query(
        &pool,
        json!({"repo":"default","source":"InformationRegister.Регистр"}),
    )
    .await;
    assert_eq!(recordset["total"], 1);
    assert_eq!(recordset["subscriptions"][0]["name"], "RecordSet");
    let constant = query(
        &pool,
        json!({"repo":"default","source":"Constant.Параметр"}),
    )
    .await;
    assert_eq!(constant["total"], 1);
    assert_eq!(constant["complete"], true);
    let missing = query(
        &pool,
        json!({"repo":"default","source":"Document.NoSuchDocumentXyz"}),
    )
    .await;
    assert_eq!(missing["total"], 2, "{missing}");
    assert_eq!(missing["complete"], false);
    assert_eq!(missing["warnings_count"], 1);
    assert!(missing["warnings"][0]
        .as_str()
        .unwrap()
        .starts_with("source_not_found: Document.NoSuchDocumentXyz"));

    for source in [
        "Documnet.Заказ",
        "Enum.Absent",
        "Catalog.Absent",
        "DocumentRef.Absent",
    ] {
        let empty = query(
            &pool,
            json!({"repo":"default","source":source,"exact_only":true}),
        )
        .await;
        assert_eq!(empty["total"], 0, "{empty}");
        assert_eq!(empty["complete"], false, "{empty}");
        assert!(empty["warnings"][0]
            .as_str()
            .unwrap()
            .starts_with("source_not_found:"));
    }
    // Модуля `M` нет в перечне метаданных, но подписки на него есть.
    let handler = query(&pool, json!({"repo":"default","handler_module":"M"})).await;
    assert_eq!(handler["handler_module_found"], true, "{handler}");
    assert!(handler["total"].as_u64().unwrap() > 0, "{handler}");

    let typo = query(&pool, json!({"repo":"default","source":"Documnet.Заказ"})).await;
    assert_eq!(typo["total"], 0);
    assert_eq!(typo["complete"], false);
    let valid = query(
        &pool,
        json!({"repo":"default","source":"Document.Заказ","event":"OnWrite"}),
    )
    .await;
    assert_eq!(valid["total"], 0);
    assert_eq!(valid["complete"], true, "{valid}");

    let object = query(
        &pool,
        json!({"repo":"default","source":"DocumentObject.Заказ"}),
    )
    .await;
    assert_eq!(object["total"], 4);
}

#[tokio::test]
async fn unresolved_cyclic_and_unknown_sources_warn_even_when_omitted() {
    let (_tmp, pool) = fixture();
    {
        let storage = pool.get().await.unwrap();
        storage.conn().execute("INSERT INTO event_subscriptions(repo,name,event,handler_module,handler_proc,type_sets_json,warnings_json)
            VALUES('default','Unknown','ПередЗаписью','M','P','[\"cfg:DefinedType.Missing\"]','[\"unknown source element: Future\"]')",[]).unwrap();
        storage
            .conn()
            .execute(
                "INSERT INTO subscription_defined_types VALUES('default','src/cf','Loop',?1)",
                [
                    json!({"sources":[],"type_sets":["cfg:DefinedType.Loop"],"warnings":[]})
                        .to_string(),
                ],
            )
            .unwrap();
        storage.conn().execute("INSERT INTO event_subscriptions(repo,name,event,handler_module,handler_proc,type_sets_json,owner)
            VALUES('default','Cycle','ПередЗаписью','M','P','[\"cfg:DefinedType.Loop\"]','src/cf')",[]).unwrap();
    }
    let result = query(
        &pool,
        json!({"repo":"default","source":"Document.Заказ","limit":1}),
    )
    .await;
    assert_eq!(result["total"], 6);
    assert_eq!(result["complete"], false);
    let warnings = result["warnings"].to_string();
    assert!(warnings.contains("Future"));
    assert!(warnings.contains("Missing"));
    assert!(warnings.contains("cyclic"));
    {
        let storage = pool.get().await.unwrap();
        storage
            .conn()
            .execute(
                "UPDATE index_state SET value='4' WHERE key='index_data_version'",
                [],
            )
            .unwrap();
    }
    let old = query(&pool, json!({"repo":"default","source":"Document.Заказ"})).await;
    assert!(old["warnings"].to_string().contains("reindex_required"));
}

/// Подписка основной конфигурации и её заимствование расширением: расширение
/// добавляет в источники свой документ, событие и обработчик в его выгрузке не
/// повторяются.
fn write_adopted_pair(base: Option<&Path>, extension: &Path) {
    if let Some(base) = base {
        write(
            &base.join("Configuration.xml"),
            r#"<MetaDataObject><Configuration><ChildObjects><Document>Заказ</Document></ChildObjects></Configuration></MetaDataObject>"#,
        );
        write(
            &base.join("EventSubscriptions/ПриЗаписиДокумента.xml"),
            r#"<MetaDataObject xmlns:v8="urn:v8"><EventSubscription uuid="1"><Properties>
            <Name>ПриЗаписиДокумента</Name><Source><v8:Type>cfg:DocumentObject.Заказ</v8:Type></Source>
            <Event>OnWrite</Event><Handler>ОбщийМодуль1.ПриЗаписиДокумента</Handler>
            </Properties></EventSubscription></MetaDataObject>"#,
        );
    }
    write(
        &extension.join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><Properties><ObjectBelonging>Native</ObjectBelonging></Properties><ChildObjects><Document>Расш1Документ</Document></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &extension.join("EventSubscriptions/ПриЗаписиДокумента.xml"),
        r#"<MetaDataObject xmlns:v8="urn:v8"><EventSubscription uuid="2"><InternalInfo/><Properties>
        <ObjectBelonging>Adopted</ObjectBelonging><Name>ПриЗаписиДокумента</Name><Comment/>
        <ExtendedConfigurationObject>1</ExtendedConfigurationObject>
        <Source><v8:Type>cfg:DocumentObject.Расш1Документ</v8:Type></Source>
        </Properties></EventSubscription></MetaDataObject>"#,
    );
}

fn index_repo(tmp: &tempfile::TempDir, root: &Path) -> Arc<StoragePool> {
    let mut storage = Storage::open_file(&tmp.path().join("adopted.db")).unwrap();
    storage.apply_schema_extensions(SCHEMA_EXTENSIONS).unwrap();
    run_index_extras(root, &mut storage).unwrap();
    storage
        .conn()
        .execute(
            "INSERT OR REPLACE INTO index_state(key,value) VALUES('index_data_version',?1)",
            [code_index_core::storage::schema::INDEX_DATA_VERSION.to_string()],
        )
        .unwrap();
    StoragePool::single(storage)
}

/// Выгрузка основной конфигурации и расширения одним деревом: заимствованная
/// подписка находится по источнику, который добавило расширение, и несёт
/// событие и обработчик основной конфигурации. Раньше строка расширения
/// отбрасывалась при разборе, и подписка на документ расширения терялась.
#[tokio::test]
async fn adopted_subscription_found_by_extension_source_with_base_handler() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    write_adopted_pair(
        Some(&root.join("src/cf")),
        &root.join("src/cfe/Расширение1"),
    );
    let pool = index_repo(&tmp, &root);

    let by_source = query(
        &pool,
        json!({"repo":"default","source":"Document.Расш1Документ"}),
    )
    .await;
    assert_eq!(by_source["total"], 1, "{by_source}");
    assert_eq!(by_source["complete"], true, "{by_source}");
    let row = &by_source["subscriptions"][0];
    assert_eq!(row["name"], "ПриЗаписиДокумента");
    assert_eq!(row["adopted"], true);
    assert_eq!(row["event"], "ПриЗаписи");
    assert_eq!(row["handler_module"], "ОбщийМодуль1");
    assert_eq!(row["handler_proc"], "ПриЗаписиДокумента");
    assert_eq!(row["inherited_from"], "src/cf");
    assert_eq!(row["extension"], "src/cfe/Расширение1");

    // Фильтры по событию и модулю видят обе строки — подписку основной
    // конфигурации и её заимствование.
    for args in [
        json!({"repo":"default","event":"OnWrite"}),
        json!({"repo":"default","handler_module":"ОбщийМодуль1"}),
    ] {
        let found = query(&pool, args.clone()).await;
        assert_eq!(found["total"], 2, "{args}: {found}");
    }
    let other = query(&pool, json!({"repo":"default","event":"BeforeWrite"})).await;
    assert_eq!(other["total"], 0, "{other}");
    assert_eq!(other["complete"], true, "{other}");
}

/// Отдельная выгрузка расширения: основной конфигурации в репозитории нет,
/// поэтому событие и обработчик неизвестны — строка отдаётся с null, а фильтр
/// по событию честно сообщает, что проверить её не может.
#[tokio::test]
async fn adopted_subscription_of_standalone_extension_is_listed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    write_adopted_pair(None, &root);
    let pool = index_repo(&tmp, &root);

    let all = query(&pool, json!({"repo":"default"})).await;
    assert_eq!(all["total"], 1, "{all}");
    let row = &all["subscriptions"][0];
    assert_eq!(row["adopted"], true);
    assert!(
        row["event"].is_null() && row["handler_proc"].is_null(),
        "{row}"
    );
    assert_eq!(row["sources"], json!(["cfg:DocumentObject.Расш1Документ"]));

    let by_source = query(&pool, json!({"repo":"default","source":"Расш1Документ"})).await;
    assert_eq!(by_source["total"], 1, "{by_source}");

    let by_event = query(&pool, json!({"repo":"default","event":"OnWrite"})).await;
    assert_eq!(by_event["total"], 0, "{by_event}");
    assert_eq!(by_event["complete"], false, "{by_event}");
    assert!(
        by_event["warnings"]
            .to_string()
            .contains("adopted subscription"),
        "{by_event}"
    );
}

/// То же в раскладке 1C:EDT: заимствованная подписка (`objectBelonging`) без
/// события и обработчика попадает в индекс и находится по источнику.
#[tokio::test]
async fn adopted_subscription_of_edt_extension_is_listed() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("repo/src");
    write(
        &src.join("Configuration/Configuration.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="c">
  <name>Расширение1</name>
  <objectBelonging>Adopted</objectBelonging>
</mdclass:Configuration>"#,
    );
    write(
        &src.join("EventSubscriptions/ПриЗаписиДокумента/ПриЗаписиДокумента.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:EventSubscription xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="2" extendedConfigurationObject="1">
  <name>ПриЗаписиДокумента</name>
  <objectBelonging>Adopted</objectBelonging>
  <source><types>DocumentObject.Расш1Документ</types></source>
</mdclass:EventSubscription>"#,
    );
    let pool = index_repo(&tmp, &tmp.path().join("repo"));
    let by_source = query(
        &pool,
        json!({"repo":"default","source":"Document.Расш1Документ"}),
    )
    .await;
    assert_eq!(by_source["total"], 1, "{by_source}");
    let row = &by_source["subscriptions"][0];
    assert_eq!(row["name"], "ПриЗаписиДокумента");
    assert_eq!(row["adopted"], true);
    assert!(row["event"].is_null(), "{row}");
}

/// Подписку основной конфигурации заимствованная строка находит по имени без
/// учёта регистра и формы Unicode — по тому же ключу, что и фильтры инструмента.
#[tokio::test]
async fn adopted_subscription_matches_base_name_by_key() {
    use unicode_normalization::UnicodeNormalization;
    // Имя с «й»: в NFD она раскладывается на «и» и знак краткости. Основа и
    // заимствование записаны в разном регистре и в разных формах — в обе стороны.
    let nfc_upper = "ПриЗаписиДокументаЙ".to_string();
    let nfc_lower = "приЗаписиДокументай".to_string();
    let nfd = |s: &str| -> String { s.nfd().collect() };
    assert_ne!(nfd(&nfc_lower), nfc_lower, "NFD обязан менять запись");
    for (base_name, extension_name) in [
        (nfc_upper.clone(), nfd(&nfc_lower)),
        (nfd(&nfc_upper), nfc_lower.clone()),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let extension = root.join("src/cfe/Расширение1");
        write_adopted_pair(Some(&root.join("src/cf")), &extension);
        for (path, name) in [
            (
                root.join("src/cf/EventSubscriptions/ПриЗаписиДокумента.xml"),
                &base_name,
            ),
            (
                extension.join("EventSubscriptions/ПриЗаписиДокумента.xml"),
                &extension_name,
            ),
        ] {
            let xml = std::fs::read_to_string(&path).unwrap().replace(
                "<Name>ПриЗаписиДокумента</Name>",
                &format!("<Name>{name}</Name>"),
            );
            std::fs::write(&path, xml).unwrap();
        }
        let pool = index_repo(&tmp, &root);
        let found = query(
            &pool,
            json!({"repo":"default","source":"Document.Расш1Документ"}),
        )
        .await;
        assert_eq!(found["total"], 1, "{found}");
        // Имя берётся из `<Name>`, а не из имени файла: у обеих строк оно своё.
        assert_eq!(found["subscriptions"][0]["name"], extension_name.as_str());
        let all = query(&pool, json!({"repo":"default"})).await;
        assert!(
            all["subscriptions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["name"] == base_name.as_str() && s.get("adopted").is_none()),
            "{all}"
        );
        assert_eq!(
            found["subscriptions"][0]["inherited_from"], "src/cf",
            "{found}"
        );
        assert_eq!(
            found["subscriptions"][0]["handler_proc"],
            "ПриЗаписиДокумента"
        );
    }
}

/// Вторая основная конфигурация с той же подпиской: событие и обработчик заданы.
fn write_second_base(root: &Path, event: &str, handler: &str) {
    write(
        &root.join("cf2/Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Document>Заказ</Document></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &root.join("cf2/EventSubscriptions/ПриЗаписиДокумента.xml"),
        &format!(
            r#"<MetaDataObject xmlns:v8="urn:v8"><EventSubscription uuid="3"><Properties>
        <Name>ПриЗаписиДокумента</Name><Source><v8:Type>cfg:DocumentObject.Заказ</v8:Type></Source>
        <Event>{event}</Event><Handler>{handler}</Handler>
        </Properties></EventSubscription></MetaDataObject>"#
        ),
    );
}

/// Две основные конфигурации в одном репозитории определяют одноимённую
/// подписку с разными обработчиками: какую из них заимствовало расширение, по
/// выгрузке не определить, поэтому событие и обработчик не подставляются, а
/// ответ помечен неполным.
#[tokio::test]
async fn adopted_subscription_with_ambiguous_base_is_not_resolved() {
    // Различие только в событии или только в процедуре — тоже неоднозначность.
    for (event, handler) in [
        ("BeforeWrite", "ОбщийМодуль1.ПриЗаписиДокумента"),
        ("OnWrite", "ОбщийМодуль1.ДругаяПроцедура"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        write_adopted_pair(Some(&root.join("cf1")), &root.join("cfe/Расширение1"));
        write_second_base(&root, event, handler);
        let pool = index_repo(&tmp, &root);
        let found = query(
            &pool,
            json!({"repo":"default","source":"Document.Расш1Документ"}),
        )
        .await;
        assert_eq!(found["total"], 1, "{event} {handler}: {found}");
        let row = &found["subscriptions"][0];
        assert_eq!(row["adopted"], true, "{event} {handler}: {found}");
        for field in ["event", "handler_module", "handler_proc"] {
            assert!(row[field].is_null(), "{field} {event} {handler}: {found}");
        }
        assert_eq!(found["complete"], false, "{event} {handler}: {found}");
    }
    // Те же событие и обработчик в обеих основах (запись в другом регистре —
    // тот же обработчик) — подстановка есть, основа — область с меньшим именем.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    write_adopted_pair(Some(&root.join("cf1")), &root.join("cfe/Расширение1"));
    write_second_base(&root, "приЗаписи", "общиймодуль1.приЗаписиДокумента");
    let pool = index_repo(&tmp, &root);
    let found = query(
        &pool,
        json!({"repo":"default","source":"Document.Расш1Документ"}),
    )
    .await;
    assert_eq!(
        found["subscriptions"][0]["inherited_from"], "cf1",
        "{found}"
    );
    assert_eq!(found["complete"], true, "{found}");

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    write_adopted_pair(Some(&root.join("cf1")), &root.join("cfe/Расширение1"));
    write_second_base(&root, "OnWrite", "ОбщийМодуль2.ПриЗаписиДокумента");
    let pool = index_repo(&tmp, &root);

    let by_source = query(
        &pool,
        json!({"repo":"default","source":"Document.Расш1Документ"}),
    )
    .await;
    assert_eq!(by_source["total"], 1, "{by_source}");
    let row = &by_source["subscriptions"][0];
    assert_eq!(row["adopted"], true, "{row}");
    assert!(
        row["event"].is_null() && row["handler_module"].is_null(),
        "{row}"
    );
    assert!(row.get("inherited_from").is_none(), "{row}");
    assert_eq!(by_source["complete"], false, "{by_source}");
    assert!(
        by_source["warnings"]
            .to_string()
            .contains("several base configurations"),
        "{by_source}"
    );

    // Фильтр по модулю одной из основ находит её подписку, но не строку
    // расширения: проверить, к какой основе она относится, нечем.
    let by_module = query(
        &pool,
        json!({"repo":"default","handler_module":"ОбщийМодуль2"}),
    )
    .await;
    assert_eq!(by_module["total"], 1, "{by_module}");
    assert!(
        by_module["subscriptions"][0].get("adopted").is_none(),
        "{by_module}"
    );
    assert_eq!(by_module["complete"], false, "{by_module}");
    let text = by_module["warnings"].to_string();
    assert!(text.contains("several base configurations"), "{by_module}");
    assert!(!text.contains("no base configuration"), "{by_module}");
}

/// Фильтр `handler_module` у заимствованной строки: короткое имя модуля находит
/// полное `CommonModule.Имя` основы, чужой модуль строку не отдаёт.
#[tokio::test]
async fn adopted_subscription_module_filter_after_substitution() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    write_adopted_pair(
        Some(&root.join("src/cf")),
        &root.join("src/cfe/Расширение1"),
    );
    let base_path = root.join("src/cf/EventSubscriptions/ПриЗаписиДокумента.xml");
    let base_xml = std::fs::read_to_string(&base_path).unwrap().replace(
        "<Handler>ОбщийМодуль1.ПриЗаписиДокумента</Handler>",
        "<Handler>CommonModule.ОбщийМодуль1.ПриЗаписиДокумента</Handler>",
    );
    std::fs::write(&base_path, base_xml).unwrap();
    let pool = index_repo(&tmp, &root);
    let short = query(
        &pool,
        json!({"repo":"default","handler_module":"ОбщийМодуль1"}),
    )
    .await;
    assert_eq!(short["total"], 2, "{short}");
    let foreign = query(
        &pool,
        json!({"repo":"default","handler_module":"ОбщийМодуль2"}),
    )
    .await;
    assert_eq!(foreign["total"], 0, "{foreign}");
    assert_eq!(foreign["complete"], true, "{foreign}");
    // Хвост имени без точки модулем не считается: `Модуль1` — не `ОбщийМодуль1`.
    let tail = query(&pool, json!({"repo":"default","handler_module":"Модуль1"})).await;
    assert_eq!(tail["total"], 0, "{tail}");
}

/// Фильтр `handler_module` с именем, которого нет, отличается от модуля без
/// подписок; русский вид типа приводится к виду индекса.
#[tokio::test]
async fn missing_handler_module_is_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    write(
        &root.join("Configuration.xml"),
        "<MetaDataObject><Configuration><ChildObjects><CommonModule>Продажи</CommonModule>\
         <CommonModule>Закупки</CommonModule><Document>Продажи</Document>\
         </ChildObjects></Configuration></MetaDataObject>",
    );
    write(
        &root.join("EventSubscriptions/ПриЗаписиПродажи.xml"),
        r#"<MetaDataObject xmlns:v8="urn:v8"><EventSubscription><Properties>
            <Name>ПриЗаписиПродажи</Name><Source><v8:Type>cfg:DocumentObject.Продажи</v8:Type></Source>
            <Event>OnWrite</Event><Handler>CommonModule.Продажи.ПриЗаписи</Handler>
            </Properties></EventSubscription></MetaDataObject>"#,
    );
    let pool = index_repo(&tmp, &root);
    // На пустом индексе подсказка говорит о нём, а не об имени модуля.
    let empty = query(&pool, json!({"repo":"default","handler_module":"Продаж"})).await;
    assert!(
        !empty["hint"].as_str().unwrap().contains("Продаж"),
        "{empty}"
    );
    pool.get()
        .await
        .unwrap()
        .conn()
        .execute(
            "INSERT INTO files (path, content_hash, language) VALUES ('Configuration.xml', '', 'xml')",
            [],
        )
        .unwrap();
    let by = |module: &'static str| {
        let pool = &pool;
        async move { query(pool, json!({"repo":"default","handler_module":module})).await }
    };
    for module in [
        "продажи",
        "CommonModule.Продажи",
        "CommonModules.Продажи",
        "ОбщийМодуль.Продажи",
        "ОбщиеМодули.Продажи",
    ] {
        let res = by(module).await;
        assert_eq!(res["total"], 1, "{module}: {res}");
        assert_eq!(res["handler_module_found"], true, "{module}: {res}");
    }
    // Модуль есть, подписок у него нет.
    for module in ["Закупки", "ОбщийМодуль.закупки", "commonmodule.Закупки"]
    {
        let res = by(module).await;
        assert_eq!(res["total"], 0, "{module}: {res}");
        assert_eq!(res["handler_module_found"], true, "{module}: {res}");
        assert!(res.get("hint").is_none(), "{module}: {res}");
    }
    // Модуля нет: признак и похожие модули, без одноимённого документа.
    for module in ["Продаж", "CommonModule.Продаж"] {
        let res = by(module).await;
        assert_eq!(res["total"], 0, "{module}: {res}");
        assert_eq!(res["handler_module_found"], false, "{module}: {res}");
        assert_eq!(
            res["did_you_mean"],
            json!(["CommonModule.Продажи"]),
            "{module}: {res}"
        );
        assert!(
            res["hint"].as_str().unwrap().contains("did_you_mean"),
            "{module}: {res}"
        );
    }
    // Одноимённый документ — не общий модуль.
    let document = by("Document.Продажи").await;
    assert_eq!(document["handler_module_found"], false, "{document}");
    // Похожих нет — подсказка на них не ссылается.
    let unlike = by("Ъъъ").await;
    assert_eq!(unlike["handler_module_found"], false, "{unlike}");
    assert_eq!(unlike["did_you_mean"], json!([]), "{unlike}");
    assert!(
        !unlike["hint"].as_str().unwrap().contains("did_you_mean"),
        "{unlike}"
    );
    // Модуль известен только по подписке, а её отсеял другой фильтр.
    pool.get()
        .await
        .unwrap()
        .conn()
        .execute(
            "INSERT INTO event_subscriptions (repo, name, event, handler_module, handler_proc) \
             VALUES ('default', 'Чужая', 'OnWrite', 'CommonModule.НетВДампе', 'П')",
            [],
        )
        .unwrap();
    for module in ["НетВДампе", "ОбщийМодуль.НетВДампе"] {
        let res = query(
            &pool,
            json!({"repo":"default","handler_module":module,"event":"BeforeWrite"}),
        )
        .await;
        assert_eq!(res["total"], 0, "{module}: {res}");
        assert_eq!(res["handler_module_found"], true, "{module}: {res}");
    }
    let all = query(&pool, json!({"repo":"default"})).await;
    assert!(all.get("handler_module_found").is_none(), "{all}");
}

/// Имя модуля сравнивается буквально: `_` и `%` в нём не подстановки. Иначе
/// опечатка находит чужую подписку, а несуществующий модуль считается найденным.
#[tokio::test]
async fn handler_module_name_is_matched_literally() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    write(
        &root.join("Configuration.xml"),
        "<MetaDataObject><Configuration><ChildObjects><CommonModule>Продажи</CommonModule>\
         </ChildObjects></Configuration></MetaDataObject>",
    );
    let pool = index_repo(&tmp, &root);
    // Модуль с настоящим подчёркиванием, его двойник с буквой на том же месте
    // и заимствованная подписка без основы: обработчик у неё пуст.
    pool.get()
        .await
        .unwrap()
        .conn()
        .execute_batch(
            "INSERT INTO files (path, content_hash, language) VALUES ('Configuration.xml', '', 'xml');
             INSERT INTO event_subscriptions (repo, name, event, handler_module, handler_proc, adopted) VALUES
                ('default', 'Продажи', 'ПриЗаписи', 'CommonModule.Продажи', 'П', 0),
                ('default', 'Подчёркивание', 'ПриЗаписи', 'CommonModule.Обмен_Сервер', 'П', 0),
                ('default', 'Двойник', 'ПриЗаписи', 'CommonModule.ОбменХСервер', 'П', 0),
                ('default', 'БезОсновы', '', '', '', 1);",
        )
        .unwrap();
    for event in [None, Some("OnWrite"), Some("BeforeWrite")] {
        let by = |module: &'static str| {
            let mut args = json!({"repo":"default","handler_module":module});
            if let Some(event) = event {
                args["event"] = json!(event);
            }
            let pool = &pool;
            async move { query(pool, args).await }
        };
        for module in [
            "Продаж_",
            "продаж_",
            "CommonModule.Продаж_",
            "ОбщийМодуль.Продаж_",
            "Прод%",
            "CommonModule_Продажи",
            "дажи",
            "",
        ] {
            let res = by(module).await;
            assert_eq!(res["total"], 0, "{module} {event:?}: {res}");
            assert_eq!(
                res["handler_module_found"], false,
                "{module} {event:?}: {res}"
            );
        }
        let expected = i32::from(event != Some("BeforeWrite"));
        for module in [
            "Обмен_Сервер",
            "обмен_сервер",
            "CommonModule.Обмен_Сервер",
            "commonmodule.ОБМЕН_СЕРВЕР",
            "ОбщийМодуль.Обмен_Сервер",
        ] {
            let res = by(module).await;
            assert_eq!(res["total"], expected, "{module} {event:?}: {res}");
            assert_eq!(
                res["handler_module_found"], true,
                "{module} {event:?}: {res}"
            );
            if expected == 1 {
                assert_eq!(
                    res["subscriptions"][0]["name"], "Подчёркивание",
                    "{module} {event:?}: {res}"
                );
            }
        }
    }
}

/// Основная конфигурация в репозитории есть, но одноимённой подписки в ней
/// нет: заимствованную строку фильтр проверить не может, и предупреждение
/// говорит именно об этом, а не об отсутствии основы.
#[tokio::test]
async fn adopted_subscription_without_named_base_subscription_warns() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    write_adopted_pair(Some(&root.join("cf")), &root.join("cfe/Расширение1"));
    let base_path = root.join("cf/EventSubscriptions/ПриЗаписиДокумента.xml");
    let base_xml = std::fs::read_to_string(&base_path).unwrap().replace(
        "<Name>ПриЗаписиДокумента</Name>",
        "<Name>ДругаяПодписка</Name>",
    );
    std::fs::write(&base_path, base_xml).unwrap();
    let pool = index_repo(&tmp, &root);
    let found = query(&pool, json!({"repo":"default","event":"OnWrite"})).await;
    assert_eq!(found["total"], 1, "{found}");
    assert_eq!(found["subscriptions"][0]["name"], "ДругаяПодписка");
    assert_eq!(found["complete"], false, "{found}");
    assert!(
        found["warnings"]
            .to_string()
            .contains("no base configuration in this repository has a subscription with this name"),
        "{found}"
    );
}

/// Одноимённая собственная подписка другого расширения основой не считается:
/// событие и обработчик берутся только у основной конфигурации.
#[tokio::test]
async fn adopted_subscription_ignores_other_extension_as_base() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    write_adopted_pair(None, &root.join("cfe/Расширение1"));
    write(
        &root.join("cfe/Расширение2/Configuration.xml"),
        r#"<MetaDataObject><Configuration><Properties><ObjectBelonging>Native</ObjectBelonging></Properties></Configuration></MetaDataObject>"#,
    );
    write(
        &root.join("cfe/Расширение2/EventSubscriptions/ПриЗаписиДокумента.xml"),
        r#"<MetaDataObject xmlns:v8="urn:v8"><EventSubscription uuid="4"><Properties>
        <Name>ПриЗаписиДокумента</Name><Source><v8:Type>cfg:DocumentObject.Заказ</v8:Type></Source>
        <Event>OnWrite</Event><Handler>Расш2Модуль.ПриЗаписиДокумента</Handler>
        </Properties></EventSubscription></MetaDataObject>"#,
    );
    let pool = index_repo(&tmp, &root);
    let found = query(
        &pool,
        json!({"repo":"default","source":"Document.Расш1Документ"}),
    )
    .await;
    assert_eq!(found["total"], 1, "{found}");
    let row = &found["subscriptions"][0];
    assert!(row["event"].is_null(), "{row}");
    assert!(row.get("inherited_from").is_none(), "{row}");
}
