use super::*;
use code_index_core::storage::Storage;
use std::collections::HashSet;
use std::io::Write;
use tempfile::TempDir;

fn fresh_storage(tmp: &TempDir) -> Storage {
    let db_path = tmp.path().join("index.db");
    let storage = Storage::open_file(&db_path).unwrap();
    storage
        .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
        .unwrap();
    storage
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::File::create(path)
        .unwrap()
        .write_all(content.as_bytes())
        .unwrap();
}

#[test]
fn unicode_decomposed_filename_joins_configuration_and_forms() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let name_nfd = "Тестовыи\u{306}Документ";
    write(
        &repo.join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Document>ТестовыйДокумент</Document></ChildObjects></Configuration></MetaDataObject>"#,
    );
    let object_xml = repo.join("Documents").join(format!("{name_nfd}.xml"));
    write(
        &object_xml,
        r#"<MetaDataObject><Document uuid="test-uuid"><Properties><Name>ТестовыйДокумент</Name><RegisterRecords><xr:Item>AccumulationRegister.ТестовыйРегистр</xr:Item></RegisterRecords></Properties><ChildObjects><Attribute><Properties><Name>Реквизит</Name><Type><v8:Type>xs:string</v8:Type></Type></Properties></Attribute></ChildObjects></Document></MetaDataObject>"#,
    );
    write(
        &repo
            .join("Documents")
            .join(name_nfd)
            .join("Forms/ФормаДокумента/Ext/Form.xml"),
        r#"<Form><Events><Event name="ПриОткрытии">ПриОткрытии</Event></Events></Form>"#,
    );
    write(
        &repo
            .join("Documents")
            .join(name_nfd)
            .join("Ext/ObjectModule.bsl"),
        "Процедура ОбработкаПроведения() Экспорт\nКонецПроцедуры",
    );
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();
    let structure: Option<String> = conn
        .query_row(
            "SELECT attributes_json FROM metadata_objects WHERE full_name = 'Document.ТестовыйДокумент'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(structure.as_deref().is_some_and(|s| s.contains("Реквизит")));
    let forms: i64 = conn
        .query_row(
            "SELECT count(*) FROM metadata_forms WHERE owner_full_name = 'Documents.ТестовыйДокумент'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(forms, 1);
    let modules: i64 = conn.query_row(
        "SELECT count(*) FROM metadata_modules WHERE object_name = 'Documents.ТестовыйДокумент'",
        [],
        |r| r.get(0),
    ).unwrap();
    assert_eq!(modules, 1);
    let recorders: i64 = conn.query_row(
        "SELECT count(*) FROM data_links WHERE from_object = 'Document.ТестовыйДокумент' AND to_object = 'AccumulationRegister.ТестовыйРегистр' AND link_kind = 'recorder'",
        [],
        |r| r.get(0),
    ).unwrap();
    assert_eq!(recorders, 1);
    run_incremental_extras(&repo, &mut storage, &[object_xml], &[]).unwrap();
    let structure: Option<String> = storage.conn().query_row(
        "SELECT attributes_json FROM metadata_objects WHERE full_name = 'Document.ТестовыйДокумент'",
        [],
        |r| r.get(0),
    ).unwrap();
    assert!(structure.as_deref().is_some_and(|s| s.contains("Реквизит")));
    let recorders: i64 = storage.conn().query_row(
        "SELECT count(*) FROM data_links WHERE from_object = 'Document.ТестовыйДокумент' AND to_object = 'AccumulationRegister.ТестовыйРегистр' AND link_kind = 'recorder'",
        [],
        |r| r.get(0),
    ).unwrap();
    assert_eq!(recorders, 1);
}

#[test]
fn unicode_equivalent_path_finds_ascii_equivalent() {
    let tmp = TempDir::new().unwrap();
    let actual = tmp.path().join("K.xml");
    write(&actual, "<x/>");
    let found = equivalent_path(&tmp.path().join("K.xml")).unwrap();
    assert_eq!(std::fs::read_to_string(found).unwrap(), "<x/>");
}

/// Предварительный отбор областей не теряет копий объекта: порядок областей прежний,
/// регистр и форма записи имени не мешают, а папка без описания не попадает.
#[test]
fn object_copies_keep_every_area_with_the_descriptor() {
    let tmp = TempDir::new().unwrap();
    let roots: Vec<std::path::PathBuf> = ["base", "ext1", "ext2", "ext3"]
        .iter()
        .map(|name| tmp.path().join(name))
        .collect();
    write(&roots[2].join("Catalogs/Ёлка.xml"), "<x/>");
    write(&roots[0].join("Catalogs/ёлка.xml"), "<x/>");
    // Та же буква двумя знаками.
    write(&roots[1].join("Catalogs/Е\u{308}лка.xml"), "<x/>");
    write(&roots[3].join("Catalogs/Ель.xml"), "<x/>");

    let mut copies = ObjectCopies::new(&roots);
    let found = |copies: &mut ObjectCopies<'_>, folder, stem| {
        let areas: Vec<_> = copies
            .roots(folder, stem)
            .iter()
            .map(|r| (*r).clone())
            .collect();
        areas
    };
    assert_eq!(found(&mut copies, "Catalogs", "Ёлка"), roots[..3]);
    assert_eq!(found(&mut copies, "Catalogs", "Ель"), roots[3..]);
    assert!(found(&mut copies, "Catalogs", "Сосна").is_empty());
    assert!(found(&mut copies, "Documents", "Ёлка").is_empty());
}

#[test]
fn subscription_scopes_survive_deep_scan_incremental_rename_and_delete() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let base = repo.join("src/cf");
    let extension = repo.join("src/cfe/Feature");
    for root in [&base, &extension] {
        write(&root.join("Configuration.xml"), "<Configuration/>");
    }
    let xml = |handler: &str| {
        format!(
            r#"<MetaDataObject xmlns:v8="urn:v8"><EventSubscription><Properties>
        <Name>Same</Name><Source><v8:TypeSet>cfg:DocumentObject</v8:TypeSet></Source>
        <Event>OnWrite</Event><Handler>{handler}.Proc</Handler></Properties></EventSubscription></MetaDataObject>"#
        )
    };
    let base_sub = base.join("EventSubscriptions/Same.xml");
    let ext_sub = extension.join("EventSubscriptions/Same.xml");
    write(&base_sub, &xml("Base"));
    write(&ext_sub, &xml("Extension"));
    let storage = fresh_storage(&tmp);
    let scan = RepoScan::build(&repo);
    assert_eq!(scan.event_sub_xmls.len(), 2);
    index_event_subscriptions(&scan, storage.conn()).unwrap();
    let rows = || {
        storage
            .conn()
            .query_row("SELECT count(*) FROM event_subscriptions", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(rows(), 2);
    write(
        &ext_sub,
        &xml("Changed").replace("<Name>Same</Name>", "<Name>Renamed</Name>"),
    );
    update_event_subscription_for_file(&repo, storage.conn(), &ext_sub).unwrap();
    assert_eq!(rows(), 2);
    assert_eq!(
        storage
            .conn()
            .query_row(
                "SELECT handler_module FROM event_subscriptions WHERE owner='src/cf'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "Base"
    );
    std::fs::remove_file(&ext_sub).unwrap();
    update_event_subscription_for_file(&repo, storage.conn(), &ext_sub).unwrap();
    assert_eq!(rows(), 1);
}

#[test]
fn incremental_config_change_adds_new_object() {
    // Фаза 3: добавление объекта в состав. Опись (ConfigDumpInfo.xml) в
    // батче — триггер сверки реестра; сам объект индексируется своим
    // корневым XML через пофайловую ветку (upsert_metadata_object).
    // Результат эквивалентен полному run_index_extras.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects><Catalog>Контрагенты</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions><Metadata name="Catalog.Контрагенты" id="k1" configVersion="v1"/></ConfigVersions></ConfigDumpInfo>"#,
    );
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let cnt = |st: &Storage| -> i64 {
        st.conn()
            .query_row(
                "SELECT COUNT(*) FROM metadata_objects WHERE repo = ?",
                params![REPO_DEFAULT],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(cnt(&storage), 1, "исходно один объект");

    // Добавили Склады: Configuration.xml + опись + корневой XML объекта + .bsl.
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects><Catalog>Контрагенты</Catalog><Catalog>Склады</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions><Metadata name="Catalog.Контрагенты" id="k1" configVersion="v1"/><Metadata name="Catalog.Склады" id="s1" configVersion="v1"/></ConfigVersions></ConfigDumpInfo>"#,
    );
    let sklady_xml = repo.join("Catalogs").join("Склады.xml");
    write(
        &sklady_xml,
        r#"<MetaDataObject><Catalog><Properties><Name>Склады</Name></Properties></Catalog></MetaDataObject>"#,
    );
    let bsl = repo
        .join("Catalogs")
        .join("Склады")
        .join("Ext")
        .join("ManagerModule.bsl");
    write(&bsl, "Процедура П() Экспорт\nКонецПроцедуры");

    let dump = repo.join("ConfigDumpInfo.xml");
    run_incremental_extras(
        &repo,
        &mut storage,
        &[repo.join("Configuration.xml"), dump, sklady_xml, bsl],
        &[],
    )
    .unwrap();

    let tmp2 = TempDir::new().unwrap();
    let mut full = fresh_storage(&tmp2);
    run_index_extras(&repo, &mut full).unwrap();

    assert_eq!(cnt(&storage), 2, "новый объект Склады заведён");
    assert_eq!(
        cnt(&storage),
        cnt(&full),
        "incremental metadata_objects == full"
    );
}

// Набор full_name объектов репо (сортированный) — надёжнее COUNT: ловит и
// переименование (число строк не меняется, а состав имён — да).
#[cfg(test)]
fn object_names(st: &Storage) -> Vec<String> {
    let conn = st.conn();
    let mut s = conn
        .prepare("SELECT full_name FROM metadata_objects WHERE repo = ? ORDER BY full_name")
        .unwrap();
    let rows = s.query_map(params![REPO_DEFAULT], |r| r.get(0)).unwrap();
    rows.map(|x| x.unwrap()).collect()
}

#[test]
fn incremental_config_change_removes_object() {
    // Фаза 3: удаление объекта из состава. Опись без объекта в батче →
    // reconcile_area каскадно убирает объект (дом уронил). Эквивалентно
    // полному пересбору.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects><Catalog>Контрагенты</Catalog><Catalog>Склады</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions><Metadata name="Catalog.Контрагенты" id="k1" configVersion="v1"/><Metadata name="Catalog.Склады" id="s1" configVersion="v1"/></ConfigVersions></ConfigDumpInfo>"#,
    );
    write(
        &repo.join("Catalogs").join("Контрагенты.xml"),
        r#"<MetaDataObject><Catalog><Properties><Name>Контрагенты</Name></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo.join("Catalogs").join("Склады.xml"),
        r#"<MetaDataObject><Catalog><Properties><Name>Склады</Name></Properties></Catalog></MetaDataObject>"#,
    );
    let sklady_bsl = repo
        .join("Catalogs")
        .join("Склады")
        .join("Ext")
        .join("ManagerModule.bsl");
    write(&sklady_bsl, "Процедура П() Экспорт\nКонецПроцедуры");
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    assert_eq!(object_names(&storage).len(), 2, "исходно два объекта");

    // Удалили Склады: опись без него + удаление его файлов с диска.
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects><Catalog>Контрагенты</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions><Metadata name="Catalog.Контрагенты" id="k1" configVersion="v1"/></ConfigVersions></ConfigDumpInfo>"#,
    );
    let sklady_xml = repo.join("Catalogs").join("Склады.xml");
    std::fs::remove_file(&sklady_xml).ok();
    std::fs::remove_file(&sklady_bsl).ok();
    let dump = repo.join("ConfigDumpInfo.xml");
    run_incremental_extras(
        &repo,
        &mut storage,
        &[repo.join("Configuration.xml"), dump],
        &[sklady_xml, sklady_bsl],
    )
    .unwrap();

    let tmp2 = TempDir::new().unwrap();
    let mut full = fresh_storage(&tmp2);
    run_index_extras(&repo, &mut full).unwrap();

    assert_eq!(
        object_names(&storage),
        object_names(&full),
        "incremental: удалённый объект убран из metadata_objects (== full)"
    );
}

#[test]
fn incremental_config_change_reflects_rename() {
    // Фаза 3: переименование = удаление старого + добавление нового. Опись
    // со сменой имени в батче → reconcile_area каскадно сносит старый;
    // новый объект индексируется своим корневым XML. Сверяем НАБОР имён.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects><Catalog>Старый</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions><Metadata name="Catalog.Старый" id="o1" configVersion="v1"/></ConfigVersions></ConfigDumpInfo>"#,
    );
    write(
        &repo.join("Catalogs").join("Старый.xml"),
        r#"<MetaDataObject><Catalog><Properties><Name>Старый</Name></Properties></Catalog></MetaDataObject>"#,
    );
    let old_bsl = repo
        .join("Catalogs")
        .join("Старый")
        .join("Ext")
        .join("ManagerModule.bsl");
    write(&old_bsl, "Процедура П() Экспорт\nКонецПроцедуры");
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    assert_eq!(object_names(&storage), vec!["Catalog.Старый".to_string()]);

    // Переименовали Старый → Новый.
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects><Catalog>Новый</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions><Metadata name="Catalog.Новый" id="n1" configVersion="v1"/></ConfigVersions></ConfigDumpInfo>"#,
    );
    let old_xml = repo.join("Catalogs").join("Старый.xml");
    std::fs::remove_file(&old_xml).ok();
    std::fs::remove_file(&old_bsl).ok();
    let new_xml = repo.join("Catalogs").join("Новый.xml");
    write(
        &new_xml,
        r#"<MetaDataObject><Catalog><Properties><Name>Новый</Name></Properties></Catalog></MetaDataObject>"#,
    );
    let new_bsl = repo
        .join("Catalogs")
        .join("Новый")
        .join("Ext")
        .join("ManagerModule.bsl");
    write(&new_bsl, "Процедура П() Экспорт\nКонецПроцедуры");
    let dump = repo.join("ConfigDumpInfo.xml");
    run_incremental_extras(
        &repo,
        &mut storage,
        &[repo.join("Configuration.xml"), dump, new_xml, new_bsl],
        &[old_xml, old_bsl],
    )
    .unwrap();

    let tmp2 = TempDir::new().unwrap();
    let mut full = fresh_storage(&tmp2);
    run_index_extras(&repo, &mut full).unwrap();

    assert_eq!(
        object_names(&storage),
        object_names(&full),
        "incremental отразил переименование объекта (== full)"
    );
}

#[test]
fn fills_metadata_objects_from_configuration_xml() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject>
  <Configuration>
<ChildObjects>
  <Catalog>Контрагенты</Catalog>
  <Document>РеализацияТоваровУслуг</Document>
</ChildObjects>
  </Configuration>
</MetaDataObject>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();

    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM metadata_objects WHERE repo = ?",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);
}

/// Мини-репо из двух sub-config'ов: базовая `cf/` и «вендорская» `cf_vendor/`,
/// в каждой по объекту с модулем. Имя объекта в `cf_vendor` другое, чтобы его
/// попадание в индекс было видно.
fn write_exclude_dirs_fixture(repo: &Path) {
    write(
        &repo.join("cf").join("Configuration.xml"),
        r#"<?xml version="1.0"?><MetaDataObject><Configuration><ChildObjects><Catalog>ОбъектА</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("cf").join("Catalogs").join("ОбъектА.xml"),
        r#"<?xml version="1.0"?><MetaDataObject><Catalog uuid="11111111-1111-1111-1111-111111111111"><Properties><Name>ОбъектА</Name></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo
            .join("cf")
            .join("Catalogs")
            .join("ОбъектА")
            .join("Ext")
            .join("ManagerModule.bsl"),
        "Процедура П() Экспорт\nКонецПроцедуры",
    );

    write(
        &repo.join("cf_vendor").join("Configuration.xml"),
        r#"<?xml version="1.0"?><MetaDataObject><Configuration><ChildObjects><Catalog>ВендорОбъект</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo
            .join("cf_vendor")
            .join("Catalogs")
            .join("ВендорОбъект.xml"),
        r#"<?xml version="1.0"?><MetaDataObject><Catalog uuid="22222222-2222-2222-2222-222222222222"><Properties><Name>ВендорОбъект</Name></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo
            .join("cf_vendor")
            .join("Catalogs")
            .join("ВендорОбъект")
            .join("Ext")
            .join("ManagerModule.bsl"),
        "Процедура П() Экспорт\nКонецПроцедуры",
    );
}

/// Инкремент видит те же области выгрузки, что полный проход, на любой глубине.
/// Прежде `src/cfe/<Имя>` он не находил, и правка объекта основы стирала из
/// индекса реквизиты и связи расширения.
#[test]
fn incremental_keeps_extension_data_in_nested_layouts() {
    let object = |name: &str, belonging: &str, attribute: &str, target: &str| {
        format!(
            r#"<MetaDataObject xmlns:v8="http://v8.1c.ru/8.1/data/core"><Catalog uuid="u"><Properties><ObjectBelonging>{belonging}</ObjectBelonging><Name>{name}</Name></Properties><ChildObjects><Attribute><Properties><Name>{attribute}</Name><Type><v8:Type>cfg:CatalogRef.{target}</v8:Type></Type></Properties></Attribute></ChildObjects></Catalog></MetaDataObject>"#
        )
    };
    let configuration = |names: &[&str]| {
        let names: String = names
            .iter()
            .map(|name| format!("<Catalog>{name}</Catalog>"))
            .collect();
        format!("<MetaDataObject><Configuration><ChildObjects>{names}</ChildObjects></Configuration></MetaDataObject>")
    };
    let schema = |dataset: &str| {
        format!(
            r#"<DataCompositionSchema xmlns="http://v8.1c.ru/8.1/data-composition-system/schema"><dataSet><name>{dataset}</name><query>ВЫБРАТЬ 1 КАК Поле</query></dataSet></DataCompositionSchema>"#
        )
    };
    // Всё, что собирается из копий объекта во всех областях.
    let snapshot = |storage: &Storage| -> Vec<String> {
        let mut rows = Vec::new();
        for sql in [
            "SELECT full_name || '|' || sub_config || '|' || COALESCE(attributes_json, '') \
             FROM metadata_objects ORDER BY 1",
            "SELECT from_object || '|' || from_path || '|' || to_object FROM data_links ORDER BY 1",
        ] {
            let mut stmt = storage.conn().prepare(sql).unwrap();
            let found = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.extend(found.map(Result::unwrap));
        }
        rows
    };

    for (base, extension) in [
        ("base", "extensions/Расш"),
        ("src/cf", "src/cfe/Расш"),
        ("a/b/c/main", "a/b/c/d/Extensions/Расш"),
        ("", "cfe/Расш"),
        // Расширение раньше основы по алфавиту.
        ("src/main", "src/CFE/Расш"),
    ] {
        let tmp = TempDir::new().unwrap();
        // Имя папки над репозиторием на порядок областей не влияет.
        let repo = tmp.path().join("cfe/repo");
        let (base_root, ext_root) = (repo.join(base), repo.join(extension));
        write(
            &base_root.join("Configuration.xml"),
            &configuration(&["Товары"]).replace(
                "</ChildObjects>",
                "<CommonTemplate>Общая_Схема</CommonTemplate></ChildObjects>",
            ),
        );
        write(
            &ext_root.join("Configuration.xml"),
            &configuration(&["Товары", "Расш_Свой"]).replace(
                "</ChildObjects>",
                "<CommonTemplate>Общая_Схема</CommonTemplate><CommonTemplate>Расш_Схема</CommonTemplate></ChildObjects>",
            ),
        );
        write(
            &ext_root.join("CommonTemplates/Расш_Схема.xml"),
            "<MetaDataObject><CommonTemplate><Properties><Name>Расш_Схема</Name></Properties></CommonTemplate></MetaDataObject>",
        );
        write(
            &ext_root.join("CommonTemplates/Расш_Схема/Ext/Template.xml"),
            &schema("Набор"),
        );
        for (root, dataset) in [(&base_root, "Основа"), (&ext_root, "Расширение")] {
            write(
                &root.join("CommonTemplates/Общая_Схема.xml"),
                "<MetaDataObject><CommonTemplate><Properties><Name>Общая_Схема</Name></Properties></CommonTemplate></MetaDataObject>",
            );
            write(
                &root.join("CommonTemplates/Общая_Схема/Ext/Template.xml"),
                &schema(dataset),
            );
        }
        let base_xml = base_root.join("Catalogs/Товары.xml");
        let own_xml = ext_root.join("Catalogs/Расш_Свой.xml");
        write(&base_xml, &object("Товары", "", "Старый", "Товары"));
        write(
            &ext_root.join("Catalogs/Товары.xml"),
            &object("Товары", "Adopted", "Расш_Ссылка", "Расш_Свой"),
        );
        write(&own_xml, &object("Расш_Свой", "Native", "Поле", "Товары"));

        assert_eq!(
            sub_config_roots(&repo),
            RepoScan::build(&repo).sub_roots,
            "{base}: области инкремента и полного прохода"
        );
        assert_eq!(
            sub_config_roots(&repo),
            [base_root.clone(), ext_root],
            "{base}"
        );

        let mut storage = fresh_storage(&tmp);
        run_index_extras(&repo, &mut storage).unwrap();
        // Общий макет-схема есть только в расширении.
        let schemas: i64 = storage
            .conn()
            .query_row(
                "SELECT count(*) FROM dcs_schemas WHERE template_full_name = 'CommonTemplate.Расш_Схема'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(schemas, 1, "{base}: схема общего макета расширения");
        // Одноимённый макет берётся из основы при любом расположении расширения.
        let source: String = storage
            .conn()
            .query_row(
                "SELECT content_file FROM dcs_schemas WHERE template_full_name = 'CommonTemplate.Общая_Схема'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            repo.join(&source),
            base_root.join("CommonTemplates/Общая_Схема/Ext/Template.xml"),
            "{base}: источник общей схемы"
        );
        // Правка основы и собственного объекта расширения.
        write(&base_xml, &object("Товары", "", "Новый", "Товары"));
        write(
            &own_xml,
            &object("Расш_Свой", "Native", "ПолеНовое", "Товары"),
        );
        run_incremental_extras(&repo, &mut storage, &[base_xml, own_xml], &[]).unwrap();

        let incremental = snapshot(&storage);
        let text = incremental.join("\n");
        for expected in ["Новый", "Расш_Ссылка", "ПолеНовое"] {
            assert!(text.contains(expected), "{base}: нет {expected}\n{text}");
        }
        assert!(
            incremental.iter().any(
                |row| row.starts_with("Catalog.Товары|") && row.ends_with("|Catalog.Расш_Свой")
            ),
            "{base}: пропала связь расширения\n{text}"
        );
        let full_tmp = TempDir::new().unwrap();
        let mut full = fresh_storage(&full_tmp);
        run_index_extras(&repo, &mut full).unwrap();
        assert_eq!(
            incremental,
            snapshot(&full),
            "{base}: инкремент и полный проход"
        );
    }
}

/// Порядок областей не зависит от порядка обхода каталога, основа первая (#145).
#[test]
fn sort_base_first_does_not_depend_on_walk_order() {
    let repo = Path::new("cfe").join("repo");
    let expected: Vec<_> = [
        "",
        "base",
        "ERP/Reports/cf",
        "External/Обработка",
        "cfe/Б",
        "extensions/А",
        "extensions/Б",
    ]
    .iter()
    .map(|path| repo.join(path))
    .collect();
    let mut reversed: Vec<_> = expected.iter().rev().cloned().collect();
    sort_base_first(&repo, &mut reversed);
    assert_eq!(reversed, expected);
    let mut rotated = expected.clone();
    rotated.rotate_left(3);
    sort_base_first(&repo, &mut rotated);
    assert_eq!(rotated, expected);
}

/// Из одноимённых макетов остаётся один и тот же при любом порядке обхода:
/// сначала основа, затем копии вне областей по пути (#145).
#[test]
fn duplicate_template_choice_does_not_depend_on_walk_order() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("base/Configuration.xml"),
        "<MetaDataObject><Configuration><ChildObjects/></Configuration></MetaDataObject>",
    );
    for (area, name) in [
        ("External/Обработка", "Внешний"),
        ("External/Обработка 2", "Внешний"),
        ("External/Обработка", "Общий"),
        ("base", "Общий"),
    ] {
        let templates = repo.join(area).join("DataProcessors/Обмен/Templates");
        write(
            &templates.join(format!("{name}.xml")),
            &format!(
                "<MetaDataObject><Template><Properties><Name>{name}</Name>\
                 <TemplateType>SpreadsheetDocument</TemplateType></Properties></Template></MetaDataObject>"
            ),
        );
        write(
            &templates.join(name).join("Ext/Template.xml"),
            "<Document/>",
        );
    }
    let storage = fresh_storage(&tmp);
    let mut scan = RepoScan::build(&repo);
    assert_eq!(scan.template_descriptors.len(), 4);
    scan.template_descriptors.sort();
    for _ in 0..2 {
        index_object_templates(&scan, storage.conn()).unwrap();
        for (name, area) in [("Внешний", "External/Обработка"), ("Общий", "base")]
        {
            let file: String = storage
                .conn()
                .query_row(
                    "SELECT json_extract(attributes_json, '$.content_file') \
                     FROM metadata_objects WHERE full_name = ?1",
                    params![format!("DataProcessor.Обмен.Template.{name}")],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                file,
                format!("{area}/DataProcessors/Обмен/Templates/{name}/Ext/Template.xml")
            );
        }
        scan.template_descriptors.reverse();
    }
}

/// #140: Конфигуратор не пишет `ObjectBelonging` собственным объектам
/// расширения. Владелец — область расширения, одинаково для полного прохода и
/// инкремента; объекты второй основной конфигурации остаются за основой.
#[test]
fn own_extension_objects_without_belonging_tag_have_owner() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let configuration = |purpose: &str, names: &[&str]| {
        let names: String = names
            .iter()
            .map(|name| format!("<Catalog>{name}</Catalog>"))
            .collect();
        format!("<MetaDataObject><Configuration><Properties>{purpose}</Properties><ChildObjects>{names}</ChildObjects></Configuration></MetaDataObject>")
    };
    let object = |kind: &str, belonging: &str, name: &str| {
        format!("<MetaDataObject><{kind}><Properties>{belonging}<Name>{name}</Name></Properties></{kind}></MetaDataObject>")
    };
    let purpose = "<ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose>";
    let adopted = "<ObjectBelonging>Adopted</ObjectBelonging>";
    for (area, purpose, names) in [
        ("base", "", vec!["Общий", "БезТега"]),
        ("cf_vendor", "", vec!["Поставщик"]),
        (
            "extensions/Р",
            "",
            vec!["Общий", "БезТега", "Свой", "Тёзка"],
        ),
        ("extensions/Я", "", vec!["Тёзка"]),
        // Расширение вне `extensions`/`cfe` узнаётся по Configuration.xml.
        ("Доработка", purpose, vec!["Отдельный"]),
    ] {
        write(
            &repo.join(area).join("Configuration.xml"),
            &configuration(purpose, &names),
        );
        for name in names {
            let belonging = if area == "extensions/Р" && name == "Общий" {
                adopted
            } else {
                ""
            };
            write(
                &repo.join(area).join(format!("Catalogs/{name}.xml")),
                &object("Catalog", belonging, name),
            );
        }
    }
    let nested = "Subsystems/Раздел/Subsystems";
    for (path, belonging, name) in [
        ("base/Subsystems/Раздел.xml".to_string(), "", "Раздел"),
        (format!("base/{nested}/Общая.xml"), "", "Общая"),
        (
            "extensions/Р/Subsystems/Раздел.xml".to_string(),
            adopted,
            "Раздел",
        ),
        (format!("extensions/Р/{nested}/Общая.xml"), "", "Общая"),
        (format!("extensions/Р/{nested}/Своя.xml"), "", "Своя"),
    ] {
        write(&repo.join(path), &object("Subsystem", belonging, name));
    }
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();
    let owners = || -> Vec<(String, String)> {
        let mut stmt = conn
            .prepare("SELECT full_name, sub_config FROM metadata_objects ORDER BY 1")
            .unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        rows.map(Result::unwrap).collect()
    };
    let full = owners();
    let owner = |name: &str| {
        let row = full.iter().find(|(full_name, _)| full_name == name);
        row.unwrap_or_else(|| panic!("нет {name}: {full:?}"))
            .1
            .as_str()
    };
    assert_eq!(owner("Catalog.Свой"), "extensions/Р");
    assert_eq!(owner("Catalog.Отдельный"), "Доработка");
    assert_eq!(owner("Catalog.Тёзка"), "extensions/Р", "первое по пути");
    assert_eq!(owner("Subsystem.Раздел.Subsystem.Своя"), "extensions/Р");
    for base in [
        "Catalog.Общий",
        "Catalog.БезТега",
        "Catalog.Поставщик",
        "Subsystem.Раздел.Subsystem.Общая",
    ] {
        assert_eq!(owner(base), "", "{base}");
    }

    conn.execute("UPDATE metadata_objects SET sub_config = 'сброшен'", [])
        .unwrap();
    let roots = sub_config_roots(&repo);
    for area in [
        "base",
        "cf_vendor",
        "extensions/Р",
        "extensions/Я",
        "Доработка",
    ] {
        for entry in walkdir::WalkDir::new(repo.join(area)).into_iter().flatten() {
            let path = entry.path();
            if entry.file_type().is_file() && entry.file_name() != "Configuration.xml" {
                upsert_metadata_object(&repo, conn, &roots, path).unwrap();
            }
        }
    }
    let incremental: Vec<_> = owners()
        .into_iter()
        .filter(|(_, owner)| owner != "сброшен")
        .collect();
    assert_eq!(incremental, full, "инкремент и полный проход");
}

/// Поиск областей не заходит внутрь выгрузки: в папках объектов лежат почти все
/// её файлы, а других областей там нет. Папка с таким же именем вне выгрузки
/// обходится как обычная.
#[test]
fn sub_config_roots_skip_dump_content() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    for path in [
        "Configuration.xml",
        "Catalogs/Х/Configuration.xml",
        "Documents/Х/Configuration.xml",
        "Ext/Configuration.xml",
        // Проект EDT рядом с выгрузкой.
        "edt/src/Configuration/Configuration.mdo",
        "edt/src/Reports/Х/Configuration.xml",
        "ERP/Reports/cf/Configuration.xml",
    ] {
        write(&repo.join(path), "<Configuration/>");
    }
    assert_eq!(
        sub_config_roots(&repo),
        [repo.clone(), repo.join("ERP/Reports/cf")]
    );
    // Репозиторий, открытый на самой папке объектов, обходится.
    let inner = repo.join("Catalogs");
    assert_eq!(sub_config_roots(&inner), [inner.join("Х")]);
}

/// Регресс: надстройка обходила дерево своим `WalkDir` без фильтра исключений,
/// находила `cf_vendor/Configuration.xml` и индексировала исключённую папку как
/// ещё одну конфигурацию — дубли во всех таблицах слоя. Теперь обход идёт с тем
/// же правилом, что у файлового индекса ядра (`exclude_dirs` из
/// `.code-index/config.json`).
#[test]
fn exclude_dirs_skips_sub_config() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write_exclude_dirs_fixture(&repo);
    write(
        &repo.join(".code-index").join("config.json"),
        r#"{"exclude_dirs":["cf_vendor"]}"#,
    );

    let roots = sub_config_roots(&repo);
    assert!(
        roots
            .iter()
            .all(|r| r.file_name().and_then(|n| n.to_str()) != Some("cf_vendor")),
        "cf_vendor не должен попасть в корни sub-config: {:?}",
        roots
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();

    let count = |sql: &str, arg: &str| -> i64 {
        conn.query_row(sql, params![REPO_DEFAULT, arg], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM metadata_objects WHERE repo = ?1 AND full_name LIKE ?2",
            "%Вендор%"
        ),
        0,
        "объект из исключённой папки не должен индексироваться"
    );
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM metadata_modules WHERE repo = ?1 AND extension_name = ?2",
            "cf_vendor"
        ),
        0,
        "модули исключённой папки не должны индексироваться"
    );
    // Базовая конфигурация обязана остаться на месте — фильтр не глушит обход.
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM metadata_objects WHERE repo = ?1 AND full_name = ?2",
            "Catalog.ОбъектА"
        ),
        1
    );
}

/// Контрольный: без `.code-index/config.json` та же папка индексируется как
/// прежде — значит тест выше ловит именно фильтр.
#[test]
fn exclude_dirs_absent_indexes_sub_config() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write_exclude_dirs_fixture(&repo);

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();

    let count = |sql: &str, arg: &str| -> i64 {
        conn.query_row(sql, params![REPO_DEFAULT, arg], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM metadata_objects WHERE repo = ?1 AND full_name LIKE ?2",
            "%Вендор%"
        ),
        1,
        "без exclude_dirs папка индексируется как обычно"
    );
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM metadata_modules WHERE repo = ?1 AND extension_name = ?2",
            "cf_vendor"
        ),
        1
    );
}

#[test]
fn nested_subsystem_synonym_filled() {
    // Синонимы собирались обходом ровно на один уровень внутри папки типа, а
    // вложенная подсистема лежит на два уровня глубже — её шапка не читалась
    // вовсе, и синоним оставался пустым (E-6).
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Subsystem>Продажи</Subsystem>
</ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("Subsystems").join("Продажи.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Subsystem><Properties>
  <Name>Продажи</Name>
  <Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Продажи и оплаты</v8:content></v8:item></Synonym>
</Properties><ChildObjects/></Subsystem></MetaDataObject>"#,
    );
    write(
        &repo
            .join("Subsystems")
            .join("Продажи")
            .join("Subsystems")
            .join("Розница.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Subsystem><Properties>
  <Name>Розница</Name>
  <Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Розничные продажи</v8:content></v8:item></Synonym>
</Properties><ChildObjects/></Subsystem></MetaDataObject>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let syn = |full: &str| -> Option<String> {
        storage
            .conn()
            .query_row(
                "SELECT synonym FROM metadata_objects WHERE repo=?1 AND full_name=?2",
                params![REPO_DEFAULT, full],
                |r| r.get::<_, Option<String>>(0),
            )
            .unwrap()
    };
    assert_eq!(
        syn("Subsystem.Продажи").as_deref(),
        Some("Продажи и оплаты")
    );
    assert_eq!(
        syn("Subsystem.Продажи.Subsystem.Розница").as_deref(),
        Some("Розничные продажи"),
        "у вложенной подсистемы синоним обязан заполняться"
    );
}

#[test]
fn incremental_bsl_delete_removes_metadata_module_row() {
    // Удаление .bsl обязано убирать строку модуля — как это делает полный
    // пересбор. Раньше пофайловая ветка умела только заводить и обновлять,
    // и строка оставалась указывать на несуществующий файл (E-5).
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?><MetaDataObject><Configuration><ChildObjects><Catalog>Склады</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("Catalogs").join("Склады.xml"),
        r#"<?xml version="1.0"?><MetaDataObject><Catalog uuid="11111111-1111-1111-1111-111111111111"><Properties><Name>Склады</Name></Properties></Catalog></MetaDataObject>"#,
    );
    let bsl = repo
        .join("Catalogs")
        .join("Склады")
        .join("Ext")
        .join("ManagerModule.bsl");
    write(
        &bsl,
        "Процедура П() Экспорт
КонецПроцедуры",
    );

    let count = |st: &Storage| -> i64 {
        st.conn()
            .query_row(
                "SELECT COUNT(*) FROM metadata_modules WHERE repo=?1 AND module_type='ManagerModule'",
                params![REPO_DEFAULT],
                |r| r.get(0),
            )
            .unwrap()
    };

    let mut inc = fresh_storage(&tmp);
    run_index_extras(&repo, &mut inc).unwrap();
    assert_eq!(count(&inc), 1, "после полной индексации строка модуля есть");

    // Модуль удалён с диска, событие пришло как deleted.
    std::fs::remove_file(&bsl).unwrap();
    run_incremental_extras(&repo, &mut inc, &[], std::slice::from_ref(&bsl)).unwrap();
    assert_eq!(count(&inc), 0, "строка удалённого модуля обязана исчезнуть");

    // Эталон: полный пересбор на том же дереве строки тоже не заводит.
    let tmp_full = TempDir::new().unwrap();
    let mut full = fresh_storage(&tmp_full);
    run_index_extras(&repo, &mut full).unwrap();
    assert_eq!(count(&full), 0, "инкремент совпадает с полным пересбором");
}

#[test]
fn object_command_module_gets_row_with_command_uuid() {
    // Модуль команды объекта раньше не попадал в перечень вовсе: владельцем
    // объявлялась сама команда и искался несуществующий файл
    // `Commands/<Команда>.xml` (E-7).
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?><MetaDataObject><Configuration><ChildObjects><Catalog>Склады</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("Catalogs").join("Склады.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Catalog uuid="11111111-1111-1111-1111-111111111111">
  <Properties><Name>Склады</Name></Properties>
  <ChildObjects>
<Command uuid="cccccccc-2222-3333-4444-555555555555">
  <Properties><Name>ПечатьЭтикеток</Name></Properties>
</Command>
<Command uuid="dddddddd-6666-7777-8888-999999999999">
  <Properties><Name>Инвентаризация</Name></Properties>
</Command>
  </ChildObjects>
</Catalog></MetaDataObject>"#,
    );
    write(
        &repo
            .join("Catalogs")
            .join("Склады")
            .join("Commands")
            .join("Инвентаризация")
            .join("Ext")
            .join("CommandModule.bsl"),
        "Процедура ОбработкаКоманды() Экспорт
КонецПроцедуры",
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let row: (String, String, String) = storage
        .conn()
        .query_row(
            "SELECT object_name, full_name, object_id FROM metadata_modules                  WHERE repo=?1 AND module_type='CommandModule'",
            params![REPO_DEFAULT],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("модуль команды объекта обязан попадать в перечень");
    assert_eq!(row.0, "Catalogs.Склады.Command.Инвентаризация");
    assert_eq!(
        row.1,
        "Catalogs.Склады.Command.Инвентаризация.CommandModule"
    );
    assert_eq!(
        row.2, "dddddddd-6666-7777-8888-999999999999",
        "идентификатор берётся у самой команды, а не у объекта"
    );
}

#[test]
fn all_object_folders_cover_known_meta_types() {
    // upsert перечня должен покрывать те же типы, что index_metadata_objects
    // вносит из Configuration.xml (все KNOWN_META_TYPES). Пропуск типа =
    // тихая дыра после снятия config_changed-триггера (Фаза 2).
    use crate::xml::configuration::KNOWN_META_TYPES;
    for mt in KNOWN_META_TYPES {
        assert!(
            ALL_OBJECT_FOLDERS.iter().any(|(_folder, t)| t == mt),
            "meta_type {} не покрыт ALL_OBJECT_FOLDERS — upsert перечня его пропустит",
            mt
        );
    }
}

#[test]
fn upsert_metadata_object_owner_and_synonym_base_first() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    // База: объект Контрагенты (без ObjectBelonging → владелец база).
    write(
        &repo.join("base").join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Контрагенты</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("Catalogs").join("Контрагенты.xml"),
        r#"<MetaDataObject xmlns:v8="http://v8.1c.ru/8.1/data/core"><Catalog><Properties><Name>Контрагенты</Name><Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Контрагенты база</v8:content></v8:item></Synonym></Properties></Catalog></MetaDataObject>"#,
    );
    // Расширение EF_A: Контрагенты заимствован (Adopted) + собственный Native.
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Контрагенты</Catalog><Catalog>МойОбъект</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Catalogs")
            .join("Контрагенты.xml"),
        r#"<MetaDataObject xmlns:v8="http://v8.1c.ru/8.1/data/core"><Catalog><Properties><Name>Контрагенты</Name><Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Контрагенты расш</v8:content></v8:item></Synonym><ObjectBelonging>Adopted</ObjectBelonging></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Catalogs")
            .join("МойОбъект.xml"),
        r#"<MetaDataObject xmlns:v8="http://v8.1c.ru/8.1/data/core"><Catalog><Properties><Name>МойОбъект</Name><Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Мой</v8:content></v8:item></Synonym><ObjectBelonging>Native</ObjectBelonging></Properties></Catalog></MetaDataObject>"#,
    );

    let storage = fresh_storage(&tmp);
    let conn = storage.conn();

    // Заимствованный объект (есть копия в base): владелец '', синоним base-first
    // (base перебивает расширенческий "Контрагенты расш").
    upsert_metadata_object(
        &repo,
        conn,
        &sub_config_roots(&repo),
        &repo.join("base").join("Catalogs").join("Контрагенты.xml"),
    )
    .unwrap();
    let (syn, sub): (Option<String>, String) = conn
        .query_row(
            "SELECT synonym, sub_config FROM metadata_objects WHERE full_name = ?",
            params!["Catalog.Контрагенты"],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        syn.as_deref(),
        Some("Контрагенты база"),
        "синоним base-first"
    );
    assert_eq!(sub, "", "Adopted/base → владелец база ''");

    // Собственный объект расширения (Native, только в ext): владелец = путь расширения.
    upsert_metadata_object(
        &repo,
        conn,
        &sub_config_roots(&repo),
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Catalogs")
            .join("МойОбъект.xml"),
    )
    .unwrap();
    let (syn2, sub2): (Option<String>, String) = conn
        .query_row(
            "SELECT synonym, sub_config FROM metadata_objects WHERE full_name = ?",
            params!["Catalog.МойОбъект"],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(syn2.as_deref(), Some("Мой"));
    assert_eq!(
        sub2, "extensions/EF_A",
        "Native → владелец = путь расширения"
    );
}

#[test]
fn fills_config_manifest_from_all_areas() {
    // Реестр config_manifest наполняется из ConfigDumpInfo.xml каждой области
    // (base + расширения). Проверяем: формат area совпадает с sub_config
    // ('' / 'extensions/EF_A'), заимствованный объект попадает в ОБЕ области,
    // под-элемент хранится с пустым config_version.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("base").join("Configuration.xml"),
        "<MetaDataObject/>",
    );
    write(
        &repo.join("base").join("ConfigDumpInfo.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ConfigDumpInfo><ConfigVersions>
  <Metadata name="Catalog.Контрагенты" id="c-uuid" configVersion="cbase">
<Metadata name="Catalog.Контрагенты.Attribute.ИНН" id="a-uuid"/>
  </Metadata>
  <Metadata name="Document.ЗаказКлиента" id="d-uuid" configVersion="zbase"/>
</ConfigVersions></ConfigDumpInfo>"#,
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Configuration.xml"),
        "<MetaDataObject/>",
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("ConfigDumpInfo.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ConfigDumpInfo><ConfigVersions>
  <Metadata name="Catalog.Контрагенты" id="c-uuid" configVersion="cext"/>
  <Metadata name="Catalog.МойОбъект" id="m-uuid" configVersion="mynative"/>
</ConfigVersions></ConfigDumpInfo>"#,
    );

    let storage = fresh_storage(&tmp);
    let conn = storage.conn();
    let scan = RepoScan::build(&repo);
    index_config_manifest(&scan, conn).unwrap();

    // Всего 5 строк: base(3) + ext(2).
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM config_manifest", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total, 5);

    // area базы = '' с версией объекта.
    let cv_base: String = conn
        .query_row(
            "SELECT config_version FROM config_manifest WHERE area = '' AND full_name = 'Catalog.Контрагенты'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cv_base, "cbase");

    // area расширения = 'extensions/EF_A' — тот же формат, что metadata_objects.sub_config.
    let cv_ext: String = conn
        .query_row(
            "SELECT config_version FROM config_manifest WHERE area = 'extensions/EF_A' AND full_name = 'Catalog.Контрагенты'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cv_ext, "cext");

    // Заимствованный объект числится в ДВУХ областях (ключевая предпосылка Фазы 2).
    let areas: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT area) FROM config_manifest WHERE full_name = 'Catalog.Контрагенты'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(areas, 2, "заимствованный объект — в base и в расширении");

    // Под-элемент: config_version пустой.
    let cv_sub: String = conn
        .query_row(
            "SELECT config_version FROM config_manifest WHERE full_name = 'Catalog.Контрагенты.Attribute.ИНН'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cv_sub, "", "под-элемент хранится без configVersion");

    // Native-объект расширения — только в его области.
    let native_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM config_manifest WHERE full_name = 'Catalog.МойОбъект'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(native_rows, 1);
}

#[test]
fn reconcile_home_delete_cascades_object() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("base").join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Удаляемый</Catalog><Catalog>Живой</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("Catalogs").join("Удаляемый.xml"),
        r#"<MetaDataObject><Catalog><Properties><Name>Удаляемый</Name></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("Catalogs").join("Живой.xml"),
        r#"<MetaDataObject><Catalog><Properties><Name>Живой</Name></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions>
  <Metadata name="Catalog.Удаляемый" id="u1" configVersion="v1">
<Metadata name="Catalog.Удаляемый.Attribute.Реквизит" id="a1"/>
  </Metadata>
  <Metadata name="Catalog.Живой" id="z1" configVersion="v2"/>
</ConfigVersions></ConfigDumpInfo>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();
    let cnt1 = |c: &rusqlite::Connection, sql: &str, p: &str| -> i64 {
        c.query_row(sql, params![p], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(
        cnt1(
            conn,
            "SELECT COUNT(*) FROM metadata_objects WHERE full_name = ?",
            "Catalog.Удаляемый"
        ),
        1
    );
    assert_eq!(
        cnt1(
            conn,
            "SELECT COUNT(*) FROM config_manifest WHERE full_name = ?",
            "Catalog.Удаляемый"
        ),
        1
    );

    // Удаляемый пропал из свежей описи (Живой остался) — уронила домашняя область.
    // Перечень ведёт Configuration.xml: объекта, оставшегося в составе, сверка по
    // описи не убирает — полный проход его бы вернул.
    write(
        &repo.join("base").join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Живой</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions>
  <Metadata name="Catalog.Живой" id="z1" configVersion="v2"/>
</ConfigVersions></ConfigDumpInfo>"#,
    );
    let stats = reconcile_area(&repo, conn, &sub_config_roots(&repo), &repo.join("base")).unwrap();
    assert_eq!(stats.deleted_objects, 1);

    assert_eq!(
        cnt1(
            conn,
            "SELECT COUNT(*) FROM metadata_objects WHERE full_name = ?",
            "Catalog.Удаляемый"
        ),
        0
    );
    assert_eq!(
        cnt1(
            conn,
            "SELECT COUNT(*) FROM config_manifest WHERE full_name LIKE ?",
            "Catalog.Удаляемый%"
        ),
        0
    );
    assert_eq!(
        cnt1(
            conn,
            "SELECT COUNT(*) FROM metadata_objects WHERE full_name = ?",
            "Catalog.Живой"
        ),
        1
    );
}

#[test]
fn reconcile_borrower_drop_keeps_object() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    // База: объект Общий (дом = база).
    write(
        &repo.join("base").join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Общий</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("Catalogs").join("Общий.xml"),
        r#"<MetaDataObject><Catalog><Properties><Name>Общий</Name></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions><Metadata name="Catalog.Общий" id="o1" configVersion="v1"/></ConfigVersions></ConfigDumpInfo>"#,
    );
    // Расширение EF_A заимствует Общий (Adopted).
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Общий</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Catalogs")
            .join("Общий.xml"),
        r#"<MetaDataObject><Catalog><Properties><Name>Общий</Name><ObjectBelonging>Adopted</ObjectBelonging></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions><Metadata name="Catalog.Общий" id="o1" configVersion="v1"/></ConfigVersions></ConfigDumpInfo>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();
    // до: объект в реестре в двух областях
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM config_manifest WHERE full_name='Catalog.Общий'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );

    // EF_A перестало заимствовать: пропал из его описи И его копия XML удалена с диска.
    std::fs::remove_file(
        repo.join("extensions")
            .join("EF_A")
            .join("Catalogs")
            .join("Общий.xml"),
    )
    .unwrap();
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions></ConfigVersions></ConfigDumpInfo>"#,
    );
    let stats = reconcile_area(
        &repo,
        conn,
        &sub_config_roots(&repo),
        &repo.join("extensions").join("EF_A"),
    )
    .unwrap();
    assert_eq!(
        stats.remerged_objects, 1,
        "заимствователь уронил — пере-сборка, не удаление"
    );
    assert_eq!(stats.deleted_objects, 0);

    let cnt2 = |c: &rusqlite::Connection, sql: &str, a: &str, b: &str| -> i64 {
        c.query_row(sql, params![a, b], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    // объект цел (дом — база); участие EF_A снято, база осталась
    assert_eq!(
        cnt2(
            conn,
            "SELECT COUNT(*) FROM metadata_objects WHERE full_name=? AND sub_config=?",
            "Catalog.Общий",
            ""
        ),
        1
    );
    assert_eq!(
        cnt2(
            conn,
            "SELECT COUNT(*) FROM config_manifest WHERE full_name=? AND area=?",
            "Catalog.Общий",
            ""
        ),
        1
    );
    assert_eq!(
        cnt2(
            conn,
            "SELECT COUNT(*) FROM config_manifest WHERE full_name=? AND area=?",
            "Catalog.Общий",
            "extensions/EF_A"
        ),
        0
    );
}

#[test]
fn reconcile_subelement_disappearance_registry_only() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("base").join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Товар</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("Catalogs").join("Товар.xml"),
        r#"<MetaDataObject><Catalog><Properties><Name>Товар</Name></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions>
  <Metadata name="Catalog.Товар" id="t1" configVersion="v1">
<Metadata name="Catalog.Товар.Attribute.Цвет" id="c1"/>
  </Metadata>
</ConfigVersions></ConfigDumpInfo>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM config_manifest WHERE full_name='Catalog.Товар.Attribute.Цвет'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );

    // Убрали реквизит Цвет; объект Товар остался.
    write(
        &repo.join("base").join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions>
  <Metadata name="Catalog.Товар" id="t1" configVersion="v1"/>
</ConfigVersions></ConfigDumpInfo>"#,
    );
    let stats = reconcile_area(&repo, conn, &sub_config_roots(&repo), &repo.join("base")).unwrap();
    assert_eq!(
        stats.deleted_objects, 0,
        "реквизит — не удаление объекта (Вариант А)"
    );
    assert_eq!(stats.remerged_objects, 0);

    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM metadata_objects WHERE full_name='Catalog.Товар'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM config_manifest WHERE full_name='Catalog.Товар.Attribute.Цвет'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM config_manifest WHERE full_name='Catalog.Товар'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn incremental_dumpinfo_change_dispatches_reconcile_cascade() {
    // Фаза 3: изменение ConfigDumpInfo.xml в батче run_incremental_extras
    // маршрутизируется в reconcile_area затронутой области. Объект пропал из
    // свежей описи домашней (base) области → каскадное удаление из индекса,
    // хотя события на Configuration.xml в пачке нет.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("base").join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Удаляемый</Catalog><Catalog>Живой</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("Catalogs").join("Удаляемый.xml"),
        r#"<MetaDataObject><Catalog><Properties><Name>Удаляемый</Name></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("Catalogs").join("Живой.xml"),
        r#"<MetaDataObject><Catalog><Properties><Name>Живой</Name></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions>
  <Metadata name="Catalog.Удаляемый" id="u1" configVersion="v1"/>
  <Metadata name="Catalog.Живой" id="z1" configVersion="v2"/>
</ConfigVersions></ConfigDumpInfo>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    {
        let conn = storage.conn();
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM metadata_objects WHERE full_name='Catalog.Удаляемый'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    // Удаляемый пропал из описи; его XML тоже удалён с диска. Батч: изменённая
    // опись (триггер сверки) + удаление объектного XML.
    // Перечень ведёт Configuration.xml: объекта, оставшегося в составе, сверка по
    // описи не убирает — полный проход его бы вернул.
    write(
        &repo.join("base").join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Живой</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions>
  <Metadata name="Catalog.Живой" id="z1" configVersion="v2"/>
</ConfigVersions></ConfigDumpInfo>"#,
    );
    let del_xml = repo.join("base").join("Catalogs").join("Удаляемый.xml");
    std::fs::remove_file(&del_xml).unwrap();
    let dump = repo.join("base").join("ConfigDumpInfo.xml");
    run_incremental_extras(&repo, &mut storage, &[dump], &[del_xml]).unwrap();

    let conn = storage.conn();
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM metadata_objects WHERE full_name='Catalog.Удаляемый'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0,
        "объект каскадно удалён через диспетчеризацию в reconcile_area"
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM config_manifest WHERE full_name LIKE 'Catalog.Удаляемый%'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0,
        "строки реестра удаляемого объекта убраны"
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM metadata_objects WHERE full_name='Catalog.Живой'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1,
        "живой объект не задет"
    );
}

#[test]
fn incremental_bsl_event_upserts_metadata_module_matches_full() {
    // .bsl-событие БЕЗ Configuration.xml в батче (config_changed=false):
    // строку metadata_modules нового модуля заводит точечная ветка
    // update_metadata_module_for_file. Результат обязан совпасть с полным
    // run_index_extras (те же classify/owner/uuid хелперы).
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?><MetaDataObject><Configuration><ChildObjects><Catalog>Склады</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("Catalogs").join("Склады.xml"),
        r#"<?xml version="1.0"?><MetaDataObject><Catalog uuid="11111111-1111-1111-1111-111111111111"><Properties><Name>Склады</Name></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo.join("ConfigDumpInfo.xml"),
        r#"<?xml version="1.0"?><ConfigDumpInfo><ConfigVersions><Metadata id="11111111-1111-1111-1111-111111111111" configVersion="VER-1"/></ConfigVersions></ConfigDumpInfo>"#,
    );
    let bsl = repo
        .join("Catalogs")
        .join("Склады")
        .join("Ext")
        .join("ManagerModule.bsl");
    write(&bsl, "Процедура П() Экспорт\nКонецПроцедуры");

    let module_row = |st: &Storage| -> Option<(String, String, Option<String>, String)> {
        st.conn()
            .query_row(
                "SELECT full_name, object_id, config_version, extension_name \
                 FROM metadata_modules WHERE repo=? AND module_type='ManagerModule'",
                params![REPO_DEFAULT],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .ok()
    };

    // Эталон: полный пересбор.
    let tmp_full = TempDir::new().unwrap();
    let mut full = fresh_storage(&tmp_full);
    run_index_extras(&repo, &mut full).unwrap();
    let full_row = module_row(&full).expect("полный пересбор завёл строку модуля");
    assert_eq!(full_row.0, "Catalogs.Склады.ManagerModule");
    assert_eq!(full_row.1, "11111111-1111-1111-1111-111111111111");
    assert_eq!(full_row.2.as_deref(), Some("VER-1"));

    // Инкрементальный путь: baseline → убрали строку модуля → .bsl-событие её
    // восстанавливает через точечную ветку (Configuration.xml в батче нет).
    let tmp_inc = TempDir::new().unwrap();
    let mut inc = fresh_storage(&tmp_inc);
    run_index_extras(&repo, &mut inc).unwrap();
    inc.conn()
        .execute(
            "DELETE FROM metadata_modules WHERE repo=? AND module_type='ManagerModule'",
            params![REPO_DEFAULT],
        )
        .unwrap();
    assert!(
        module_row(&inc).is_none(),
        "строку убрали для чистоты теста"
    );

    run_incremental_extras(&repo, &mut inc, std::slice::from_ref(&bsl), &[]).unwrap();
    let inc_row = module_row(&inc).expect("точечная ветка восстановила строку");
    assert_eq!(
        inc_row, full_row,
        "инкрементальный upsert модуля == полный пересбор"
    );
}

#[test]
fn stats_drifted_threshold_is_1_5x_with_floor() {
    // Пол: мелкие таблицы (обе величины < 1000) не триггерят, даже кратно.
    assert!(!stats_drifted(30, Some(10)), "3×, но обе < FLOOR");
    assert!(!stats_drifted(500, None), "нет статы, но таблица < FLOOR");
    // Рост крупной таблицы: 1.5× ровно — дрейф, 1.33× — нет.
    assert!(stats_drifted(9000, Some(6000)), "1.5× ровно");
    assert!(!stats_drifted(8000, Some(6000)), "1.33× — не дрейф");
    // Срез: до /1.5 — дрейф, 0.75× — нет.
    assert!(
        stats_drifted(4000, Some(6000)),
        "6000/1.5 = 4000 — дрейф вниз"
    );
    assert!(!stats_drifted(4500, Some(6000)), "0.75× — не дрейф");
    // Нет статистики, но таблица уже крупная.
    assert!(stats_drifted(5000, None));
}

#[test]
fn maybe_analyze_runs_when_graph_grows() {
    let tmp = TempDir::new().unwrap();
    let storage = fresh_storage(&tmp);
    let conn = storage.conn();
    // Наполняем data_links выше пола; статистики ещё нет.
    for i in 0..1500 {
        conn.execute(
            "INSERT OR IGNORE INTO data_links \
             (repo, from_object, from_path, to_object, link_kind, is_composite, is_universal) \
             VALUES (?, 'Catalog.A', ?, ?, 'attr', 0, 0)",
            params![REPO_DEFAULT, format!("p{}", i), format!("Catalog.T{}", i)],
        )
        .unwrap();
    }
    assert!(
        analyzed_row_count(conn, "data_links").is_none(),
        "до ANALYZE статы нет"
    );

    maybe_analyze_graph_tables(conn).unwrap();

    let rec = analyzed_row_count(conn, "data_links");
    assert!(rec.is_some(), "ANALYZE должен был записать sqlite_stat1");
    assert!(
        rec.unwrap() >= 1000,
        "записанное число строк отражает реальный размер"
    );
}

/// Регресс #27: `analyzed_row_count` брал первую строку `sqlite_stat1`, а ею
/// оказывался частичный индекс — его число записей меньше строк таблицы, и
/// `stats_drifted` находил дрейф ≥1.5× на неизменных данных. Здесь 1000 рёбер,
/// из них 600 с известным адресом цели: частичный `idx_pcg_callee_key` даёт
/// 600, полный `idx_pcg_caller` — 1000.
#[test]
fn analyzed_row_count_ignores_partial_index_rows() {
    let tmp = TempDir::new().unwrap();
    let storage = fresh_storage(&tmp);
    let conn = storage.conn();
    for i in 0..1000 {
        let callee: Option<String> = (i < 600).then(|| format!("P{}", i % 50));
        conn.execute(
            "INSERT INTO proc_call_graph \
             (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) \
             VALUES (?, ?, ?, ?, 'direct')",
            params![
                REPO_DEFAULT,
                format!("M::C{}", i),
                format!("C{}", i),
                callee
            ],
        )
        .unwrap();
    }
    conn.execute("ANALYZE", []).unwrap();

    // Первой в sqlite_stat1 лежит строка частичного индекса — ровно то, что
    // раньше принималось за размер таблицы.
    let first: String = conn
        .query_row(
            "SELECT stat FROM sqlite_stat1 WHERE tbl = 'proc_call_graph' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let first_rows: i64 = first.split_whitespace().next().unwrap().parse().unwrap();
    assert_eq!(first_rows, 600, "частичный индекс содержит 600 строк");

    assert_eq!(
        analyzed_row_count(conn, "proc_call_graph"),
        Some(1000),
        "размер таблицы берётся по полному индексу, а не по частичному"
    );
    assert!(
        !stats_drifted(1000, analyzed_row_count(conn, "proc_call_graph")),
        "неизменённые данные не дают ложного дрейфа"
    );
}

#[test]
fn idempotent_repeated_runs_dont_dupe() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Catalog>X</Catalog>
</ChildObjects></Configuration></MetaDataObject>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    run_index_extras(&repo, &mut storage).unwrap();
    run_index_extras(&repo, &mut storage).unwrap();

    let count: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM metadata_objects WHERE repo = ?",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1, "повторный run не должен плодить дубликаты");
}

#[test]
fn extras_present_requires_meta_and_terms() {
    use crate::processor::BslLanguageProcessor;
    use code_index_core::extension::processor::LanguageProcessor;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects><Catalog>X</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    let mut storage = fresh_storage(&tmp);
    let proc = BslLanguageProcessor::new();

    // 1. Свежая БД — extras пусты → false (демон сделает полный проход).
    assert!(!proc.extras_present(&storage), "пустые extras → false");

    // 2. metadata_objects наполнено, но .bsl нет → terms пусты → всё ещё false
    //    (гейт требует ОБЕ ключевые таблицы непустыми).
    run_index_extras(&repo, &mut storage).unwrap();
    assert!(
        !proc.extras_present(&storage),
        "metadata без слов процедур → false"
    );

    // 3. Добавили механический терм → обе таблицы непусты → true
    //    (рестарт демона при неизменных данных может пропустить пересбор).
    storage
        .conn()
        .execute(
            "INSERT INTO procedure_enrichment (repo, proc_key, terms, signature, updated_at) \
             VALUES (?1, 'X.bsl::П', 'термин', 'mech:v1', 0)",
            params![REPO_DEFAULT],
        )
        .unwrap();
    assert!(
        proc.extras_present(&storage),
        "metadata_objects + mech-terms непусты → true"
    );
}

/// Модель дошла до каждой процедуры, посчитанных слов не осталось. Надстройка
/// по-прежнему на месте (демон не пересобирает её при каждом запуске), а полный
/// проход слов модели не теряет.
#[test]
fn extras_present_on_fully_enriched_index() {
    use crate::processor::BslLanguageProcessor;
    use code_index_core::extension::processor::LanguageProcessor;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut storage = fresh_storage(&tmp);
    write_terms_fixture(&repo, &storage);
    run_index_extras(&repo, &mut storage).unwrap();
    let enriched = storage
        .conn()
        .execute(
            "UPDATE procedure_enrichment SET terms = 'слова модели', signature = 'gpt-x'",
            [],
        )
        .unwrap();
    assert_eq!(enriched, 1);
    let proc = BslLanguageProcessor::new();
    assert!(proc.extras_present(&storage), "сразу после enrich");

    // Без отметок фаз: слова процедур собираются заново.
    ExtrasResume::forget(storage.conn()).unwrap();
    run_index_extras(&repo, &mut storage).unwrap();
    assert!(proc.extras_present(&storage), "после полного прохода");
    let rows: Vec<(String, String)> = storage
        .conn()
        .prepare("SELECT terms, signature FROM procedure_enrichment")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(rows, [("слова модели".to_string(), "gpt-x".to_string())]);
}

/// Мини-репо для тестов механических термов: общий модуль с синонимом
/// и процедурой с комментарием. files/functions заполняются вручную
/// (как будто core-парсер уже отработал — extras его не запускают).
fn write_terms_fixture(repo: &Path, storage: &Storage) {
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <CommonModule>РаботаСоШтрихкодами</CommonModule>
</ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("CommonModules").join("РаботаСоШтрихкодами.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject xmlns:v8="http://v8.1c.ru/8.1/data/core">
  <CommonModule>
<Properties>
  <Name>РаботаСоШтрихкодами</Name>
  <Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Работа со штрихкодами</v8:content></v8:item></Synonym>
</Properties>
  </CommonModule>
</MetaDataObject>"#,
    );
    write(
        &repo
            .join("CommonModules")
            .join("РаботаСоШтрихкодами")
            .join("Ext")
            .join("Module.bsl"),
        "// Уточняет данные номенклатуры по штрихкоду.\n\
         &НаСервере\n\
         Процедура УточнитьДанныеПоШтрихкоду() Экспорт\n\
         КонецПроцедуры\n",
    );
    let conn = storage.conn();
    conn.execute(
        "INSERT INTO files (path, content_hash, language) \
         VALUES ('CommonModules/РаботаСоШтрихкодами/Ext/Module.bsl', 'h', 'bsl')",
        [],
    )
    .unwrap();
    let fid: i64 = conn
        .query_row("SELECT id FROM files WHERE language='bsl'", [], |r| {
            r.get(0)
        })
        .unwrap();
    conn.execute(
        "INSERT INTO functions (file_id, name, line_start) \
         VALUES (?, 'УточнитьДанныеПоШтрихкоду', 3)",
        params![fid],
    )
    .unwrap();
}

#[test]
fn mechanical_terms_include_name_synonym_and_comment() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut storage = fresh_storage(&tmp);
    write_terms_fixture(&repo, &storage);

    run_index_extras(&repo, &mut storage).unwrap();

    let (terms, sig): (String, String) = storage
        .conn()
        .query_row(
            "SELECT terms, signature FROM procedure_enrichment \
             WHERE repo = ?1 AND proc_key = ?2",
            params![
                REPO_DEFAULT,
                "CommonModules/РаботаСоШтрихкодами/Ext/Module.bsl::УточнитьДанныеПоШтрихкоду"
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(
        terms.contains("уточнить данные по штрихкоду"),
        "слова имени: {terms}"
    );
    assert!(
        terms.contains("работа со штрихкодами"),
        "синоним объекта: {terms}"
    );
    assert!(
        terms.contains("уточняет данные номенклатуры"),
        "комментарий: {terms}"
    );
    assert_eq!(sig, crate::terms::MECH_SIGNATURE);

    // FTS (trigram): словоформа и подстрока находят процедуру.
    for q in ["штрихкод", "уточн", "работа со штрихкодами"] {
        let hits: i64 = storage
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM fts_procedure_enrichment WHERE terms MATCH ?1",
                params![q],
                |r| r.get(0),
            )
            .unwrap();
        assert!(hits >= 1, "FTS должен находить '{q}'");
    }
}

#[test]
fn mechanical_terms_dont_touch_llm_rows() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut storage = fresh_storage(&tmp);
    write_terms_fixture(&repo, &storage);
    // Существующая LLM-запись той же процедуры.
    storage
        .conn()
        .execute(
            "INSERT INTO procedure_enrichment (repo, proc_key, terms, signature, updated_at) \
             VALUES (?1, ?2, 'llm-термины, бережно сохранить', 'openai_compatible:m', 1)",
            params![
                REPO_DEFAULT,
                "CommonModules/РаботаСоШтрихкодами/Ext/Module.bsl::УточнитьДанныеПоШтрихкоду"
            ],
        )
        .unwrap();

    run_index_extras(&repo, &mut storage).unwrap();

    let (terms, sig): (String, String) = storage
        .conn()
        .query_row(
            "SELECT terms, signature FROM procedure_enrichment \
             WHERE repo = ?1 AND proc_key = ?2",
            params![
                REPO_DEFAULT,
                "CommonModules/РаботаСоШтрихкодами/Ext/Module.bsl::УточнитьДанныеПоШтрихкоду"
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        terms, "llm-термины, бережно сохранить",
        "LLM-строка не перетёрта"
    );
    assert_eq!(sig, "openai_compatible:m");
}

/// Слова модели переживают правку файла и уходят вместе с ним — и при точечном
/// обновлении, и при полном проходе обоими путями. Файл, ставший двоичным,
/// остаётся на диске, но из индекса убран.
#[test]
fn model_terms_go_away_with_their_file() {
    for (way, on_disk) in [
        ("точечно", false),
        ("точечно", true),
        ("целиком", false),
        ("целиком из разбора", false),
    ] {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let mut storage = fresh_storage(&tmp);
        write_terms_fixture(&repo, &storage);
        run_index_extras(&repo, &mut storage).unwrap();
        let rel = "CommonModules/РаботаСоШтрихкодами/Ext/Module.bsl";
        storage
            .conn()
            .execute(
                "UPDATE procedure_enrichment SET terms = 'слова модели', signature = 'gpt-x'",
                [],
            )
            .unwrap();
        let rebuild = |storage: &mut Storage,
                       changed: &[std::path::PathBuf],
                       deleted: &[std::path::PathBuf]| match way {
            "точечно" => run_incremental_extras(&repo, storage, changed, deleted).unwrap(),
            "целиком" => index_procedure_terms(&repo, storage.conn()).unwrap(),
            _ => {
                storage
                    .conn()
                    .execute_batch(
                        "CREATE TABLE _proc_terms_staging (proc_key TEXT, proc_name TEXT, \
                         object_meta_type TEXT, object_name TEXT, comment TEXT)",
                    )
                    .unwrap();
                build_procedure_terms_from_staging(storage.conn()).unwrap();
            }
        };
        let rows = |storage: &Storage| -> (i64, i64) {
            let count = |sql: &str| storage.conn().query_row(sql, [], |r| r.get(0)).unwrap();
            (
                count("SELECT COUNT(*) FROM procedure_enrichment WHERE signature = 'gpt-x'"),
                count("SELECT COUNT(*) FROM fts_procedure_enrichment WHERE terms MATCH 'модели'"),
            )
        };

        let module = repo.join(rel);
        rebuild(&mut storage, std::slice::from_ref(&module), &[]);
        assert_eq!(rows(&storage), (1, 1), "{way}: файл на месте");

        let id = storage.get_file_id_by_path(rel).unwrap().unwrap();
        storage.delete_file(id).unwrap();
        if on_disk {
            rebuild(&mut storage, &[module], &[]);
        } else {
            std::fs::remove_file(&module).unwrap();
            rebuild(&mut storage, &[], &[module]);
        }
        assert_eq!(rows(&storage), (0, 0), "{way}, на диске: {on_disk}");
    }
}

#[test]
fn incremental_terms_update_and_cleanup() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut storage = fresh_storage(&tmp);
    write_terms_fixture(&repo, &storage);
    run_index_extras(&repo, &mut storage).unwrap();

    let bsl_abs = repo
        .join("CommonModules")
        .join("РаботаСоШтрихкодами")
        .join("Ext")
        .join("Module.bsl");

    // Файл «изменился»: добавилась процедура (в functions и на диске).
    write(
        &bsl_abs,
        "// Уточняет данные номенклатуры по штрихкоду.\n\
         &НаСервере\n\
         Процедура УточнитьДанныеПоШтрихкоду() Экспорт\n\
         КонецПроцедуры\n\
         \n\
         // Печатает этикетку со штрихкодом.\n\
         Процедура НапечататьЭтикетку() Экспорт\n\
         КонецПроцедуры\n",
    );
    {
        let conn = storage.conn();
        let fid: i64 = conn
            .query_row("SELECT id FROM files WHERE language='bsl'", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO functions (file_id, name, line_start) \
             VALUES (?, 'НапечататьЭтикетку', 7)",
            params![fid],
        )
        .unwrap();
    }
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&bsl_abs), &[]).unwrap();

    let count: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM procedure_enrichment WHERE repo = ?1 AND signature LIKE 'mech:%'",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 2, "после инкремента — термы обеих процедур");
    let terms: String = storage
        .conn()
        .query_row(
            "SELECT terms FROM procedure_enrichment WHERE repo = ?1 AND proc_key LIKE '%НапечататьЭтикетку'",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert!(terms.contains("напечатать этикетку"), "{terms}");
    assert!(terms.contains("печатает этикетку"), "{terms}");

    // Слова обеих процедур теперь дала модель. Процедура исчезла из файла — её
    // строка уходит, строка живой остаётся (issue #195).
    let llm = |storage: &Storage| -> Vec<String> {
        let conn = storage.conn();
        let mut stmt = conn
            .prepare(
                "SELECT proc_key FROM procedure_enrichment WHERE signature = 'gpt-x' ORDER BY 1",
            )
            .unwrap();
        let rows = stmt.query_map([], |r| r.get(0)).unwrap();
        rows.collect::<rusqlite::Result<_>>().unwrap()
    };
    storage
        .conn()
        .execute_batch(
            "UPDATE procedure_enrichment SET signature = 'gpt-x', terms = 'слова от модели'; \
             DELETE FROM functions WHERE name = 'НапечататьЭтикетку';",
        )
        .unwrap();
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&bsl_abs), &[]).unwrap();
    let left = llm(&storage);
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].ends_with("::УточнитьДанныеПоШтрихкоду"), "{left:?}");

    // Полный проход: то же правило.
    storage
        .conn()
        .execute(
            "INSERT INTO procedure_enrichment (repo, proc_key, terms, signature) \
             VALUES (?1, 'Нет/Module.bsl::Пропала', 'слова от модели', 'gpt-x')",
            params![REPO_DEFAULT],
        )
        .unwrap();
    run_index_extras(&repo, &mut storage).unwrap();
    assert_eq!(llm(&storage), left);

    // Файл удалён → строк о нём не остаётся, чьи бы слова там ни были.
    std::fs::remove_file(&bsl_abs).unwrap();
    storage
        .conn()
        .execute_batch("DELETE FROM functions; DELETE FROM files;")
        .unwrap();
    run_incremental_extras(&repo, &mut storage, &[], &[bsl_abs]).unwrap();
    let after: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM procedure_enrichment WHERE repo = ?1",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(after, 0, "после удаления файла строки о нём зачищены");
}

#[test]
fn fills_event_subscriptions() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("EventSubscriptions").join("MySub.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject>
  <EventSubscription>
<Properties>
  <Name>MySub</Name>
  <Source><Type><v8:Type>cfg:DocumentRef.X</v8:Type></Type></Source>
  <Event>ПриЗаписи</Event>
  <Handler>МойМодуль.МойОбработчик</Handler>
</Properties>
  </EventSubscription>
</MetaDataObject>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let row: (String, String, String) = storage
        .conn()
        .query_row(
            "SELECT name, handler_module, handler_proc FROM event_subscriptions WHERE repo = ?",
            params![REPO_DEFAULT],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        row,
        ("MySub".into(), "МойМодуль".into(), "МойОбработчик".into())
    );
}

#[test]
fn call_graph_includes_extension_override() {
    // Перехват &Вместо ПробитьЧек в расширении → ребро extension_override
    // ПробитьЧек → EEРМК_ПробитьЧек. Источник — functions.override_*.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><Properties><Name>C</Name></Properties></Configuration></MetaDataObject>"#,
    );
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();
    // Перехватчик в functions (как будто его распарсил core-парсер из CFE).
    conn.execute(
        "INSERT INTO files (path, content_hash, language) \
         VALUES ('extensions/E/Documents/X/Ext/Form/Module.bsl', 'h', 'bsl')",
        [],
    )
    .unwrap();
    let fid: i64 = conn
        .query_row(
            "SELECT id FROM files WHERE path LIKE '%Module.bsl'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO functions (file_id, name, override_type, override_target) \
         VALUES (?, 'EEРМК_ПробитьЧек', 'Вместо', 'ПробитьЧек')",
        params![fid],
    )
    .unwrap();
    build_call_graph(conn).unwrap();
    let cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM proc_call_graph \
             WHERE call_type = 'extension_override' \
               AND caller_proc_key = 'ПробитьЧек' AND callee_proc_name = 'EEРМК_ПробитьЧек'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        cnt, 1,
        "должно появиться ребро перехвата extension_override"
    );

    // Инкрементальный rebuild идемпотентен (не дублирует ребро).
    rebuild_call_graph_extension_override(conn).unwrap();
    let cnt2: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM proc_call_graph WHERE call_type = 'extension_override'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cnt2, 1, "rebuild не должен дублировать ребро");
}

/// Файл модуля на диске и в таблицах ядра, как его записал бы индексатор.
fn put_parsed_module(repo: &Path, conn: &rusqlite::Connection, path: &str, text: &str) {
    use code_index_core::parser::{bsl::BslParser, LanguageParser};

    write(&repo.join(path), text);
    let parsed = BslParser::new().parse(text, path).unwrap();
    let id = ensure_file(conn, path);
    for table in ["functions", "calls"] {
        conn.execute(&format!("DELETE FROM {table} WHERE file_id = ?1"), [id])
            .unwrap();
    }
    for f in &parsed.functions {
        conn.execute(
            "INSERT INTO functions (file_id, name, args, body, line_start, override_type, override_target)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![id, f.name, f.args, f.body, f.line_start as i64, f.override_type, f.override_target],
        )
        .unwrap();
    }
    for c in &parsed.calls {
        conn.execute(
            "INSERT INTO calls (file_id, caller, callee, line) VALUES (?1, ?2, ?3, ?4)",
            params![id, c.caller, c.callee, c.line as i64],
        )
        .unwrap();
    }
}

/// Конфигурация `base` и два расширения: общий модуль `Цены` и справочник
/// `Товары` с формой.
fn proceed_call_repo(repo: &Path) {
    for area in ["base", "extensions/А", "extensions/Б"] {
        let root = repo.join(area);
        let object = |path: &str, tag: &str, name: &str| {
            let belonging = if area == "base" { "Native" } else { "Adopted" };
            write(
                &root.join(path),
                &format!(
                    "<MetaDataObject><{tag} uuid=\"{area}-{name}\"><Properties>\
                     <ObjectBelonging>{belonging}</ObjectBelonging><Name>{name}</Name>\
                     </Properties></{tag}></MetaDataObject>"
                ),
            );
        };
        object("CommonModules/Цены.xml", "CommonModule", "Цены");
        object("Catalogs/Товары.xml", "Catalog", "Товары");
        object("Catalogs/Товары/Forms/Форма.xml", "Form", "Форма");
        write(
            &root.join("Configuration.xml"),
            "<MetaDataObject><Configuration><ChildObjects><CommonModule>Цены</CommonModule>\
             <Catalog>Товары</Catalog></ChildObjects></Configuration></MetaDataObject>",
        );
    }
}

/// #152: `ПродолжитьВызов` в перехватчике `&Вместо` ведёт в исходный метод.
#[test]
fn proceed_call_is_bound_to_the_original_method() {
    const COMMON: &str = "CommonModules/Цены/Ext/Module.bsl";
    const ORIGINAL: &str = "Функция Цель() Экспорт\nКонецФункции\n";
    let modules = [
        COMMON,
        "Catalogs/Товары/Ext/ObjectModule.bsl",
        "Catalogs/Товары/Ext/ManagerModule.bsl",
        "Catalogs/Товары/Forms/Форма/Ext/Form/Module.bsl",
    ];
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    proceed_call_repo(&repo);
    let mut st = fresh_storage(&tmp);
    let put = |st: &Storage, area: &str, module: &str, text: &str| {
        put_parsed_module(&repo, st.conn(), &format!("{area}/{module}"), text);
    };
    // `Цель` есть в каждом модуле: одного имени для адреса мало.
    for module in modules {
        put(&st, "base", module, ORIGINAL);
        put(
            &st,
            "extensions/А",
            module,
            r#"&Вместо("Цель")
Функция А_Цель()
    Возврат ПродолжитьВызов();
КонецФункции

&Вместо("НетТакого")
Функция А_Нет()
    Возврат ПродолжитьВызов();
КонецФункции

&После("Цель")
Процедура А_После()
    ПродолжитьВызов();
КонецПроцедуры

Процедура Обычная()
    ПродолжитьВызов();
КонецПроцедуры
"#,
        );
        put(
            &st,
            "extensions/Б",
            module,
            "&Around(\"цЕЛЬ\")\nFunction Б_Цель()\n    Return PROCEEDwithCall();\nEndFunction\n",
        );
    }
    run_index_extras(&repo, &mut st).unwrap();

    let bound = |st: &Storage, area: &str, module: &str, caller: &str| -> Vec<(String, String)> {
        let path = format!("extensions/{area}/{module}");
        crate::qualified_callers::bound_callees(st, &path, caller)
            .targets()
            .map(|(name, path)| (path.clone(), name.clone()))
            .collect()
    };
    for module in modules {
        let target = vec![(format!("base/{module}"), "Цель".to_string())];
        assert_eq!(bound(&st, "А", module, "А_Цель"), target, "{module}");
        assert_eq!(bound(&st, "Б", module, "Б_Цель"), target, "{module}");
        for caller in ["А_Нет", "А_После", "Обычная"] {
            let edges = bound(&st, "А", module, caller);
            assert!(edges.is_empty(), "{module}, {caller}: {edges:?}");
        }
    }
    // Тот же адрес видит `get_callers` с `callee_path_glob`.
    let base = format!("base/{COMMON}");
    let callers = crate::qualified_callers::resolved_callers(&st, "Цель", &|p| p == base).unwrap();
    let mut names: Vec<_> = callers.iter().map(|c| c.caller.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["А_Цель", "Б_Цель"]);

    // Правка только модуля конфигурации: метода нет, метод вернулся, метод
    // определён дважды. Граф после пачки равен полному пересбору.
    let twice = format!("#Если Сервер Тогда\n{ORIGINAL}#Иначе\n{ORIGINAL}#КонецЕсли\n");
    for (text, expected) in [
        ("Функция Другая() Экспорт\nКонецФункции\n", 0),
        (ORIGINAL, 1),
        (twice.as_str(), 0),
    ] {
        put(&st, "base", COMMON, text);
        run_incremental_extras(&repo, &mut st, &[repo.join(&base)], &[]).unwrap();
        for (area, caller) in [("А", "А_Цель"), ("Б", "Б_Цель")] {
            assert_eq!(
                bound(&st, area, COMMON, caller).len(),
                expected,
                "{area}: {text}"
            );
        }
        let incremental = snapshot_direct_keys(st.conn());
        build_call_graph(st.conn()).unwrap();
        assert_eq!(snapshot_direct_keys(st.conn()), incremental, "{text}");
    }
}

/// Вызов по имени из модуля расширения ведёт в тот же модуль основы, если своей
/// процедуры с этим именем нет, и не уходит к экспортной тёзке другого модуля.
#[test]
fn extension_calls_reach_the_same_base_module() {
    const FORM: &str = "Catalogs/Товары/Forms/Форма/Ext/Form/Module.bsl";
    const MANAGER: &str = "Catalogs/Товары/Ext/ManagerModule.bsl";
    let modules = [FORM, MANAGER, "Catalogs/Товары/Ext/ObjectModule.bsl"];
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    proceed_call_repo(&repo);
    let mut st = fresh_storage(&tmp);
    let put =
        |st: &Storage, path: &str, text: &str| put_parsed_module(&repo, st.conn(), path, text);
    let base_text = "Процедура Шаг()\nКонецПроцедуры\n\nПроцедура Своя()\nКонецПроцедуры\n";
    // Единственный экспорт с этим именем во всей конфигурации.
    let foreign =
        "Процедура Шаг() Экспорт\nКонецПроцедуры\n\nПроцедура Чужой() Экспорт\nКонецПроцедуры\n";
    put(&st, "base/CommonModules/Цены/Ext/Module.bsl", foreign);
    for module in modules {
        put(&st, &format!("base/{module}"), base_text);
        put(
            &st,
            &format!("extensions/А/{module}"),
            "Процедура А_Старт()\n\tшАГ();\n\tСвоя();\n\tЧужой();\n\tНетТакой();\nКонецПроцедуры\n\n\
             Процедура Своя()\nКонецПроцедуры\n",
        );
    }
    run_index_extras(&repo, &mut st).unwrap();

    let bound = |st: &Storage, module: &str| -> Vec<String> {
        let path = format!("extensions/А/{module}");
        let mut found: Vec<String> = crate::qualified_callers::bound_callees(st, &path, "А_Старт")
            .targets()
            .map(|(name, path)| format!("{path}::{name}"))
            .collect();
        found.sort();
        found
    };
    let foreign_key = |name: &str| format!("base/CommonModules/Цены/Ext/Module.bsl::{name}");
    for module in modules {
        assert_eq!(
            bound(&st, module),
            [
                format!("base/{module}::Шаг"),
                foreign_key("Чужой"),
                format!("extensions/А/{module}::Своя"),
            ],
            "{module}"
        );
    }

    // Правится только модуль основы: процедура переименована, вернулась, модуль
    // удалён и появился снова. Граф после пачки равен полному пересбору.
    let base = format!("base/{FORM}");
    let renamed = "Процедура Шаг2()\nКонецПроцедуры\n";
    for (step, text) in [
        ("переименована", Some(renamed)),
        ("вернулась", Some(base_text)),
        ("модуль удалён", None),
        ("модуль появился", Some(base_text)),
    ] {
        let file = repo.join(&base);
        match text {
            Some(text) => {
                put(&st, &base, text);
                run_incremental_extras(&repo, &mut st, &[file], &[]).unwrap();
            }
            None => {
                std::fs::remove_file(&file).unwrap();
                for table in ["functions", "calls"] {
                    let sql = format!(
                        "DELETE FROM {table} WHERE file_id = (SELECT id FROM files WHERE path = ?1)"
                    );
                    st.conn().execute(&sql, [&base]).unwrap();
                }
                st.conn()
                    .execute("DELETE FROM files WHERE path = ?1", [&base])
                    .unwrap();
                run_incremental_extras(&repo, &mut st, &[], &[file]).unwrap();
            }
        }
        let expected = match text {
            Some(text) if text == base_text => format!("{base}::Шаг"),
            _ => foreign_key("Шаг"),
        };
        assert!(bound(&st, FORM).contains(&expected), "{step}");
        let incremental = snapshot_direct_keys(st.conn());
        build_call_graph(st.conn()).unwrap();
        assert_eq!(snapshot_direct_keys(st.conn()), incremental, "{step}");
    }
}

#[test]
fn call_graph_combines_subscriptions_and_form_events() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    // EventSubscription
    write(
        &repo.join("EventSubscriptions").join("Sub.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject>
  <EventSubscription>
<Properties>
  <Name>Sub</Name>
  <Source><Type><v8:Type>cfg:DocumentRef.X</v8:Type></Type></Source>
  <Event>ПриЗаписи</Event>
  <Handler>М.П</Handler>
</Properties>
  </EventSubscription>
</MetaDataObject>"#,
    );
    // Form
    write(
        &repo
            .join("Documents")
            .join("X")
            .join("Forms")
            .join("Ф")
            .join("Ext")
            .join("Form.xml"),
        r#"<?xml version="1.0"?>
<Form><Events>
  <Event name="ПриОткрытии">ПриОткрытии</Event>
</Events></Form>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();

    let by_type: Vec<(String, i64)> = conn
        .prepare("SELECT call_type, COUNT(*) FROM proc_call_graph GROUP BY call_type")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let map: std::collections::HashMap<String, i64> = by_type.into_iter().collect();
    assert_eq!(map.get("subscription").copied(), Some(1), "одна подписка");
    assert_eq!(
        map.get("form_event").copied(),
        Some(1),
        "один обработчик формы"
    );
    // direct рёбер не должно быть — `calls` core пуст (нет .bsl-кода).
    assert!(map.get("direct").copied().unwrap_or(0) == 0);
}

/// Адрес обработчика подписки: регистр процедуры не важен, префикс `CommonModule.`
/// необязателен, а одноимённые процедуры в модулях двух областей адреса не дают.
#[test]
fn subscription_handlers_resolve_by_folded_name_and_stay_empty_when_ambiguous() {
    let tmp = TempDir::new().unwrap();
    let storage = fresh_storage(&tmp);
    let conn = storage.conn();
    conn.execute_batch(
        "INSERT INTO files (id, path, content_hash, language) VALUES
             (1, 'base/М.bsl', '', 'bsl'), (2, 'ext/М.bsl', '', 'bsl');
         INSERT INTO functions (file_id, name) VALUES
             (1, 'ПриЗаписи'), (1, 'Общая'), (1, 'Соседняя'), (2, 'ОБЩАЯ');
         INSERT INTO metadata_modules
             (repo, full_name, object_name, module_type, object_id, property_id, code_path, extension_name)
         VALUES
             ('default', 'CommonModules.М.Module', 'CommonModules.М', 'Module', '', '', 'base/М.bsl', ''),
             ('default', 'CommonModules.М.Module', 'CommonModules.М', 'Module', '', '', 'ext/М.bsl', 'ext');
         INSERT INTO event_subscriptions (repo, name, event, handler_module, handler_proc) VALUES
             ('default', 'А', 'OnWrite', 'CommonModule.М', 'ПРИЗАПИСИ'),
             ('default', 'Б', 'OnWrite', 'М', 'ПриЗаписи'),
             ('default', 'В', 'OnWrite', 'CommonModule.М', 'Общая'),
             ('default', 'Г', 'OnWrite', 'CommonModule.М', 'НетТакой'),
             ('default', 'Д', 'OnWrite', '', '');",
    )
    .unwrap();
    rebuild_call_graph_subscription(conn).unwrap();
    let edges: Vec<(String, Option<String>)> = conn
        .prepare(
            "SELECT callee_proc_name, callee_proc_key FROM proc_call_graph \
             WHERE call_type = 'subscription' ORDER BY callee_proc_name",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let found = Some("base/М.bsl::ПриЗаписи".to_string());
    assert_eq!(
        edges,
        [
            ("CommonModule.М.НетТакой".to_string(), None),
            ("CommonModule.М.Общая".to_string(), None),
            ("CommonModule.М.ПРИЗАПИСИ".to_string(), found.clone()),
            ("М.ПриЗаписи".to_string(), found),
        ]
    );
}

/// Этап 4f: у не-direct слоёв появляется адрес цели. До него `callee_proc_key`
/// был пуст у ВСЕХ рёбер подписок, событий форм и перехватов — из-за этого
/// `get_callers` по обработчику подписки отвечал «вызывающих нет», а
/// `find_path_bsl` не мог пройти сквозь платформенную точку входа.
#[test]
fn non_direct_edges_get_callee_address() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    // Обработчик подписки живёт в общем модуле.
    write(
        &repo
            .join("CommonModules")
            .join("М")
            .join("Ext")
            .join("Module.bsl"),
        "Процедура П() Экспорт\nКонецПроцедуры\n",
    );
    write(
        &repo.join("EventSubscriptions").join("Sub.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject>
  <EventSubscription>
<Properties>
  <Name>Sub</Name>
  <Source><Type><v8:Type>cfg:DocumentRef.X</v8:Type></Type></Source>
  <Event>ПриЗаписи</Event>
  <Handler>М.П</Handler>
</Properties>
  </EventSubscription>
</MetaDataObject>"#,
    );
    // Обработчик формы живёт в модуле формы.
    write(
        &repo
            .join("Documents")
            .join("X")
            .join("Forms")
            .join("Ф")
            .join("Ext")
            .join("Form.xml"),
        r#"<?xml version="1.0"?>
<Form><Events>
  <Event name="ПриОткрытии">ПриОткрытии</Event>
</Events></Form>"#,
    );
    write(
        &repo
            .join("Documents")
            .join("X")
            .join("Forms")
            .join("Ф")
            .join("Ext")
            .join("Form")
            .join("Module.bsl"),
        "Процедура ПриОткрытии()\nКонецПроцедуры\n",
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();

    // Ядро в юнит-тесте надстройки не запускается: `files`, `functions` и
    // `metadata_modules` наполняет индексатор ядра. Кладём их прямо — так
    // проверяется именно резолвер адресов, а не разбор .bsl (он покрыт тестами
    // ядра). Пути и имена — как в боевой раскладке выгрузки.
    conn.execute_batch(
        "INSERT INTO files (id, path, content_hash, language, lines_total) VALUES
             (1, 'CommonModules/М/Ext/Module.bsl', 'h1', 'bsl', 3),
             (2, 'Documents/X/Forms/Ф/Ext/Form/Module.bsl', 'h2', 'bsl', 3);
         INSERT INTO functions (file_id, name, line_start, line_end) VALUES
             (1, 'П', 1, 3),
             (2, 'ПриОткрытии', 1, 3);
         INSERT INTO metadata_modules
             (repo, full_name, object_name, module_type, object_id, property_id, code_path) VALUES
             ('default', 'CommonModules.М.Module', 'CommonModules.М', 'Module', 'u1', 'p1',
              'CommonModules/М/Ext/Module.bsl'),
             ('default', 'Documents.X.Form.Ф.FormModule', 'Documents.X.Form.Ф', 'FormModule', 'u2', 'p2',
              'Documents/X/Forms/Ф/Ext/Form/Module.bsl');",
    )
    .unwrap();

    // Пересборка слоёв — тот же путь, что и в бою: вставка рёбер, затем резолв.
    call_graph::rebuild_call_graph_subscription(conn).unwrap();
    call_graph::rebuild_call_graph_form_event(conn).unwrap();

    let sub_key: Option<String> = conn
        .query_row(
            "SELECT callee_proc_key FROM proc_call_graph WHERE call_type = 'subscription'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        sub_key.as_deref(),
        Some("CommonModules/М/Ext/Module.bsl::П"),
        "обработчик подписки обязан получить адрес в общем модуле"
    );

    let form_key: Option<String> = conn
        .query_row(
            "SELECT callee_proc_key FROM proc_call_graph WHERE call_type = 'form_event'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        form_key.as_deref(),
        Some("Documents/X/Forms/Ф/Ext/Form/Module.bsl::ПриОткрытии"),
        "обработчик формы обязан получить адрес в модуле формы"
    );
}

/// Регрессия, найденная приёмкой на живой базе: **повторная** точечная
/// индексация одного и того же файла падала на UNIQUE-ключе графа
/// (`proc_call_graph.repo, caller_proc_key, callee_proc_name, call_type`).
///
/// Механика: пофайловая очистка снимала ребро только как `direct`, рядом
/// оставалась пометка `platform` от предыдущего прохода, а классификация
/// платформенных вызовов переводит `direct` в `platform` и упирается в уже
/// существующую строку. Первый проход проходит, второй — падает, поэтому тест
/// делает ровно два прохода и проверяет, что ребро осталось одно.
#[test]
fn repeated_incremental_update_keeps_platform_edge_single() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let rel = "CommonModules/М/Ext/Module.bsl";
    let module = repo
        .join("CommonModules")
        .join("М")
        .join("Ext")
        .join("Module.bsl");
    write(
        &module,
        "Процедура П()\n    Сообщить(Число(\"1\"));\nКонецПроцедуры\n",
    );

    let storage = fresh_storage(&tmp);
    let conn = storage.conn();
    // Ядро в этом тесте не запускается: строки `files`/`functions`/`calls`
    // кладём прямо — проверяется только пофайловая ветка надстройки.
    conn.execute_batch(
        "INSERT INTO files (id, path, content_hash, language, lines_total) VALUES
             (1, 'CommonModules/М/Ext/Module.bsl', 'h', 'bsl', 3);
         INSERT INTO functions (file_id, name, line_start, line_end) VALUES
             (1, 'П', 1, 3);
         INSERT INTO calls (file_id, caller, callee, line) VALUES
             (1, 'П', 'Число', 2);",
    )
    .unwrap();

    let paths = vec![rel.to_string()];
    for pass in 1..=2 {
        call_graph::create_batch_scope(conn, &paths).unwrap();
        call_graph::update_call_graph_direct_for_file(&repo, conn, &module).unwrap();
        edge_rules::resolve_and_prune_batch_edges(conn)
            .unwrap_or_else(|e| panic!("проход {pass} упал: {e}"));
    }

    let rows: Vec<(String, String, Option<String>)> = conn
        .prepare("SELECT call_type, callee_proc_name, callee_proc_key FROM proc_call_graph")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(rows.len(), 1, "ребро должно остаться одно: {rows:?}");
    assert_eq!(
        rows[0].0, "platform",
        "вызов глобальной функции платформы помечен классом platform"
    );
    assert!(rows[0].2.is_none(), "адреса у платформенного вызова нет");
}

#[test]
fn fills_metadata_forms_from_dump_layout() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    // Реалистичный layout DumpConfigToFiles:
    //   Documents/Реализация/Forms/ФормаДокумента/Ext/Form.xml
    let form_path = repo
        .join("Documents")
        .join("Реализация")
        .join("Forms")
        .join("ФормаДокумента")
        .join("Ext")
        .join("Form.xml");
    write(
        &form_path,
        r#"<?xml version="1.0"?>
<Form>
  <Events>
<Event name="ПриОткрытии">ПриОткрытии</Event>
  </Events>
</Form>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let row: (String, String, String) = storage
        .conn()
        .query_row(
            "SELECT owner_full_name, form_name, handlers_json FROM metadata_forms WHERE repo = ?",
            params![REPO_DEFAULT],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(row.0, "Documents.Реализация");
    assert_eq!(row.1, "ФормаДокумента");
    assert!(row.2.contains("ПриОткрытии"));
}

#[test]
fn broken_form_diagnostic_is_replaced_on_repair_and_removed_on_deletion() {
    use rusqlite::OptionalExtension;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    let form = repo.join("Documents/Invoice/Forms/DocumentForm/Ext/Form.xml");
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    for sql in crate::schema::SCHEMA_EXTENSIONS {
        conn.execute_batch(sql).unwrap();
    }
    let state = || {
        conn.query_row(
            "SELECT handlers_json, parse_errors_json FROM metadata_forms",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .unwrap()
    };
    let truncated = "<Form>\n<Event name=\"OnOpen\">Open</Event>\n<ChildItems>";
    write(&form, truncated);
    index_metadata_forms(&RepoScan::build(repo), &conn).unwrap();
    let (handlers, error) = state().unwrap();
    assert_eq!(handlers, "[]");
    assert!(error.unwrap().contains("строка 3"));

    let roots = [repo.to_path_buf()];
    write(&form, &format!("{truncated}</ChildItems></Form>"));
    update_metadata_forms_for_file(repo, &conn, &roots, &form).unwrap();
    let (handlers, error) = state().unwrap();
    assert!(handlers.contains("\"handler\":\"Open\""));
    assert!(error.is_none());

    write(&form, "<Form>\n<<<<<<< HEAD\n</Form>");
    update_metadata_forms_for_file(repo, &conn, &roots, &form).unwrap();
    let (handlers, error) = state().unwrap();
    assert_eq!(handlers, "[]");
    assert!(error.unwrap().contains("строка 2"));

    std::fs::remove_file(&form).unwrap();
    update_metadata_forms_for_file(repo, &conn, &roots, &form).unwrap();
    assert!(state().is_none());
}

#[test]
fn shared_form_preserves_base_when_extension_changes_or_is_removed() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let base = repo.join("base");
    let extension = repo.join("extensions/nested/project/Feature");
    write(&base.join("Configuration.xml"), "<Configuration/>");
    write(&extension.join("Configuration.xml"), "<Configuration/>");
    let relative = "Catalogs/Items/Forms/ItemForm/Ext/Form.xml";
    write(
        &base.join(relative),
        r#"<Form><Event name="OnOpen">BaseOpen</Event></Form>"#,
    );
    write(
        &extension.join(relative),
        r#"<Form><Event name="OnOpen">ExtOpen</Event>
        <BaseForm><Event name="OnOpen">BaseOpen</Event></BaseForm></Form>"#,
    );
    let storage = fresh_storage(&tmp);
    let conn = storage.conn();
    index_metadata_forms(&RepoScan::build(&repo), conn).unwrap();
    let handlers = || {
        let json: String = conn
            .query_row("SELECT handlers_json FROM metadata_forms", [], |r| r.get(0))
            .unwrap();
        serde_json::from_str::<Vec<serde_json::Value>>(&json).unwrap()
    };
    let full = handlers();
    assert_eq!(full.len(), 2);
    assert_eq!(full[0]["handler"], "BaseOpen");
    assert_eq!(full[1]["handler"], "ExtOpen");
    assert_eq!(full[0]["source_path"], format!("base/{relative}"));
    let roots = [base, extension.clone()];
    write(
        &extension.join(relative),
        r#"<Form><Event name="OnOpen">ExtOpenAfterEdit</Event></Form>"#,
    );
    update_metadata_forms_for_file(&repo, conn, &roots, &extension.join(relative)).unwrap();
    assert_eq!(handlers()[1]["handler"], "ExtOpenAfterEdit");
    std::fs::remove_file(extension.join(relative)).unwrap();
    update_metadata_forms_for_file(&repo, conn, &roots, &extension.join(relative)).unwrap();
    let saved = handlers();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0]["handler"], "BaseOpen");
}

/// Макет объекта заводится в перечень отдельной строкой — с владельцем,
/// синонимом и видом макета. До этого макетов объектов в перечне не было
/// вовсе: файл на диске читался, а поиск по имени отвечал «ничего нет», и
/// ответ выглядел как устаревший индекс.
#[test]
fn object_template_registered_with_passport() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Catalog>Контрагенты</Catalog>
</ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("Catalogs").join("Контрагенты.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Catalog><Properties><Name>Контрагенты</Name></Properties>
<ChildObjects/></Catalog></MetaDataObject>"#,
    );
    let template_dir = repo.join("Catalogs").join("Контрагенты").join("Templates");
    write(
        &template_dir.join("ПечатьКарточки.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject xmlns:v8="v8"><Template><Properties>
  <Name>ПечатьКарточки</Name>
  <Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Печать карточки</v8:content></v8:item></Synonym>
  <TemplateType>SpreadsheetDocument</TemplateType>
</Properties></Template></MetaDataObject>"#,
    );
    write(
        &template_dir
            .join("ПечатьКарточки")
            .join("Ext")
            .join("Template.xml"),
        "<Document/>",
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let (name, synonym, passport): (String, Option<String>, String) = storage
        .conn()
        .query_row(
            "SELECT name, synonym, attributes_json FROM metadata_objects \
             WHERE repo = ? AND full_name = 'Catalog.Контрагенты.Template.ПечатьКарточки'",
            params![REPO_DEFAULT],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("макет объекта должен быть в перечне");
    assert_eq!(name, "ПечатьКарточки");
    assert_eq!(synonym.as_deref(), Some("Печать карточки"));
    let passport: serde_json::Value = serde_json::from_str(&passport).unwrap();
    assert_eq!(passport["owner"].as_str(), Some("Catalog.Контрагенты"));
    assert_eq!(
        passport["template_type"].as_str(),
        Some("SpreadsheetDocument")
    );
    // Сам объект-владелец из перечня никуда не делся.
    let owners: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM metadata_objects WHERE repo = ? AND full_name = 'Catalog.Контрагенты'",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(owners, 1);
}

/// Расширение файла содержимого зависит от вида макета: табличный документ и
/// схема компоновки лежат в `.xml`, текстовый документ — в `.txt`. Подставлять
/// `.xml` всем подряд нельзя: у текстовых макетов паспорт тогда указывает на
/// несуществующий файл и лживо сообщает «содержимого нет в индексе».
#[test]
fn text_template_content_file_found_by_real_extension() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Catalog>Классификаторы</Catalog>
</ChildObjects></Configuration></MetaDataObject>"#,
    );
    let templates = repo
        .join("Catalogs")
        .join("Классификаторы")
        .join("Templates");
    write(
        &templates.join("ДанныеКлассификатора.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Template><Properties><Name>ДанныеКлассификатора</Name>
<TemplateType>TextDocument</TemplateType></Properties></Template></MetaDataObject>"#,
    );
    write(
        &templates
            .join("ДанныеКлассификатора")
            .join("Ext")
            .join("Template.txt"),
        "код;наименование\n001;первый\n",
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let passport: String = storage
        .conn()
        .query_row(
            "SELECT attributes_json FROM metadata_objects \
             WHERE repo = ? AND full_name = 'Catalog.Классификаторы.Template.ДанныеКлассификатора'",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    let passport: serde_json::Value = serde_json::from_str(&passport).unwrap();
    assert!(
        passport["content_file"]
            .as_str()
            .unwrap_or_default()
            .ends_with("Template.txt"),
        "у текстового макета содержимое в .txt: {passport}"
    );
    assert!(
        passport["content_size_bytes"].as_u64().unwrap_or(0) > 0,
        "размер файла содержимого должен быть известен: {passport}"
    );
}

/// Двоичное содержимое (внешняя компонента, двоичные данные) в текстовый
/// индекс не попадает в принципе. Списывать это на предел размера неверно —
/// причина в паспорте должна называться по факту.
#[test]
fn binary_template_content_note_names_the_real_reason() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Catalog>Оборудование</Catalog>
</ChildObjects></Configuration></MetaDataObject>"#,
    );
    let templates = repo.join("Catalogs").join("Оборудование").join("Templates");
    write(
        &templates.join("ДрайверУстройства.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Template><Properties><Name>ДрайверУстройства</Name>
<TemplateType>AddIn</TemplateType></Properties></Template></MetaDataObject>"#,
    );
    write(
        &templates
            .join("ДрайверУстройства")
            .join("Ext")
            .join("Template.zip"),
        "PK\u{3}\u{4}двоичное",
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let passport: String = storage
        .conn()
        .query_row(
            "SELECT attributes_json FROM metadata_objects \
             WHERE repo = ? AND full_name = 'Catalog.Оборудование.Template.ДрайверУстройства'",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    let passport: serde_json::Value = serde_json::from_str(&passport).unwrap();
    assert_eq!(passport["content_indexed"].as_bool(), Some(false));
    assert!(
        passport["content_note"]
            .as_str()
            .unwrap_or_default()
            .contains("двоичное"),
        "причина должна называться по факту, а не сваливаться на размер: {passport}"
    );
}

/// Содержимое крупного макета в индекс не берётся (печатные формы доходят до
/// девяти мегабайт). Паспорт обязан честно об этом сказать, иначе поиск по
/// тексту макета молча вернёт ноль и это опять прочтётся как «индекс неполон».
#[test]
fn template_without_indexed_content_is_marked() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Document>Реализация</Document>
</ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo
            .join("Documents")
            .join("Реализация")
            .join("Templates")
            .join("Накладная.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Template><Properties><Name>Накладная</Name></Properties></Template></MetaDataObject>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let passport: String = storage
        .conn()
        .query_row(
            "SELECT attributes_json FROM metadata_objects \
             WHERE repo = ? AND full_name = 'Document.Реализация.Template.Накладная'",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .expect("макет должен быть в перечне и без проиндексированного содержимого");
    let passport: serde_json::Value = serde_json::from_str(&passport).unwrap();
    assert_eq!(passport["content_indexed"].as_bool(), Some(false));
    assert!(
        passport["content_note"]
            .as_str()
            .unwrap_or_default()
            .contains("нет файла содержимого"),
        "у макета без файла содержимого причина должна называться прямо: {passport}"
    );
}

/// Точечная ветка наблюдателя: правка описания макета обновляет его паспорт,
/// удаление файла — убирает строку из перечня.
#[test]
fn incremental_updates_and_removes_object_template() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Catalog>Номенклатура</Catalog>
</ChildObjects></Configuration></MetaDataObject>"#,
    );
    let template_xml = repo
        .join("Catalogs")
        .join("Номенклатура")
        .join("Templates")
        .join("Ценник.xml");
    write(
        &template_xml,
        r#"<?xml version="1.0"?>
<MetaDataObject><Template><Properties><Name>Ценник</Name>
<TemplateType>SpreadsheetDocument</TemplateType></Properties></Template></MetaDataObject>"#,
    );
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    // Вид макета сменили — паспорт обязан догнать.
    write(
        &template_xml,
        r#"<?xml version="1.0"?>
<MetaDataObject><Template><Properties><Name>Ценник</Name>
<TemplateType>DataCompositionSchema</TemplateType></Properties></Template></MetaDataObject>"#,
    );
    update_object_template_for_file(
        &repo,
        storage.conn(),
        &sub_config_roots(&repo),
        &template_xml,
    )
    .unwrap();
    let passport: String = storage
        .conn()
        .query_row(
            "SELECT attributes_json FROM metadata_objects \
             WHERE repo = ? AND full_name = 'Catalog.Номенклатура.Template.Ценник'",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        passport.contains("DataCompositionSchema"),
        "вид макета должен обновиться: {passport}"
    );

    // Файл удалён — строка уходит.
    std::fs::remove_file(&template_xml).unwrap();
    update_object_template_for_file(
        &repo,
        storage.conn(),
        &sub_config_roots(&repo),
        &template_xml,
    )
    .unwrap();
    let left: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM metadata_objects \
             WHERE repo = ? AND full_name = 'Catalog.Номенклатура.Template.Ценник'",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        left, 0,
        "макет удалённого файла не должен оставаться в перечне"
    );
}

/// Вложенная подсистема должна попадать в реестр объектов (в
/// Configuration.xml её нет — там только верхний уровень), а цель состава,
/// записанная идентификатором (так выгружаются заимствованные объекты в
/// расширениях), — разворачиваться в имя по описи выгрузки.
#[test]
fn nested_subsystem_registered_and_identifier_target_resolved() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();

    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Subsystem>Продажи</Subsystem>
  <Catalog>Контрагенты</Catalog>
</ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("Catalogs").join("Контрагенты.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Catalog uuid="aaaaaaaa-1111-2222-3333-444444444444">
<Properties><Name>Контрагенты</Name></Properties><ChildObjects/></Catalog></MetaDataObject>"#,
    );
    write(
        &repo.join("Subsystems").join("Продажи.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject xmlns:xr="x" xmlns:xsi="y"><Subsystem><Properties>
  <Name>Продажи</Name>
  <Content><xr:Item xsi:type="xr:MDObjectRef">Catalog.Контрагенты</xr:Item></Content>
</Properties><ChildObjects/></Subsystem></MetaDataObject>"#,
    );
    // Вложенная подсистема: в Configuration.xml не перечислена, цель состава
    // указана идентификатором.
    write(
        &repo
            .join("Subsystems")
            .join("Продажи")
            .join("Subsystems")
            .join("Розница.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject xmlns:xr="x" xmlns:xsi="y"><Subsystem><Properties>
  <Name>Розница</Name>
  <Content><xr:Item xsi:type="xr:MDObjectRef">aaaaaaaa-1111-2222-3333-444444444444</xr:Item></Content>
</Properties><ChildObjects/></Subsystem></MetaDataObject>"#,
    );
    write(
        &repo.join("ConfigDumpInfo.xml"),
        r#"<?xml version="1.0"?>
<ConfigDumpInfo configVersion="v0">
  <Metadata name="Catalog.Контрагенты" id="aaaaaaaa-1111-2222-3333-444444444444" configVersion="v1"/>
</ConfigDumpInfo>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();

    let nested: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM metadata_objects \
             WHERE full_name='Subsystem.Продажи.Subsystem.Розница'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        nested, 1,
        "вложенная подсистема должна быть в реестре объектов"
    );

    let resolved: String = conn
        .query_row(
            "SELECT to_object FROM data_links WHERE link_kind='subsystem_content' \
             AND from_object='Subsystem.Продажи.Subsystem.Розница'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        resolved, "Catalog.Контрагенты",
        "идентификатор в составе подсистемы должен разворачиваться в имя объекта"
    );
}

/// Создать фикстуру конфигурации с источниками конфиг-уровня и ролью.
fn write_config_level_fixture(repo: &Path) {
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects/></Configuration></MetaDataObject>"#,
    );
    // Подсистема с составом (2 объекта).
    write(
        &repo.join("Subsystems").join("Продажи.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject xmlns:xr="x" xmlns:xsi="y"><Subsystem><Properties>
  <Name>Продажи</Name>
  <Content>
<xr:Item xsi:type="xr:MDObjectRef">Document.РеализацияТоваровУслуг</xr:Item>
<xr:Item xsi:type="xr:MDObjectRef">Catalog.Контрагенты</xr:Item>
  </Content>
</Properties><ChildObjects/></Subsystem></MetaDataObject>"#,
    );
    // План обмена: Content.xml.
    write(
        &repo
            .join("ExchangePlans")
            .join("Обмен")
            .join("Ext")
            .join("Content.xml"),
        r#"<?xml version="1.0"?>
<ExchangePlanContent xmlns="z">
  <Item><Metadata>Catalog.Номенклатура</Metadata><AutoRecord>Deny</AutoRecord></Item>
</ExchangePlanContent>"#,
    );
    // Определяемый тип: составной (2 ссылочных, 1 примитив отброшен).
    write(
        &repo.join("DefinedTypes").join("Адресат.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject xmlns:v8="c"><DefinedType><Properties><Name>Адресат</Name>
  <Type>
<v8:Type>cfg:CatalogRef.Пользователи</v8:Type>
<v8:Type>cfg:EnumRef.ВидыДат</v8:Type>
<v8:Type>xs:string</v8:Type>
  </Type>
</Properties></DefinedType></MetaDataObject>"#,
    );
    // Функциональная опция: Location в ресурс регистра.
    write(
        &repo.join("FunctionalOptions").join("ФО.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><FunctionalOption><Properties><Name>ФО</Name>
  <Location>InformationRegister.Настройки.Resource.Значение</Location>
  <Content/></Properties></FunctionalOption></MetaDataObject>"#,
    );
    // Роль: Read=true и Posting=false на документе.
    write(
        &repo
            .join("Roles")
            .join("Роль1")
            .join("Ext")
            .join("Rights.xml"),
        r#"<?xml version="1.0"?>
<Rights xmlns="r"><object>
  <name>Document.РеализацияТоваровУслуг</name>
  <right><name>Read</name><value>true</value></right>
  <right><name>Posting</name><value>false</value></right>
</object></Rights>"#,
    );
}

#[test]
fn fills_metadata_refs_and_role_rights() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write_config_level_fixture(&repo);

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();

    // subsystem_content: 2 ребра, from_object = Subsystem.Продажи.
    let subs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM data_links WHERE link_kind='subsystem_content' \
             AND from_object='Subsystem.Продажи'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(subs, 2, "subsystem_content");

    // exchange_plan_content: ExchangePlan.Обмен → Catalog.Номенклатура.
    let ep: String = conn
        .query_row(
            "SELECT to_object FROM data_links WHERE link_kind='exchange_plan_content' \
             AND from_object='ExchangePlan.Обмен'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ep, "Catalog.Номенклатура");

    // defined_type_content: 2 ссылочных, is_composite=1, примитив отброшен.
    let (dt_cnt, dt_comp): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), MAX(is_composite) FROM data_links \
             WHERE link_kind='defined_type_content' AND from_object='DefinedType.Адресат'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(dt_cnt, 2, "defined_type_content edges");
    assert_eq!(dt_comp, 1, "defined_type_content is_composite");

    // functional_option_location: FunctionalOption.ФО → InformationRegister.Настройки.
    let (fo_to, fo_path): (String, String) = conn
        .query_row(
            "SELECT to_object, from_path FROM data_links \
             WHERE link_kind='functional_option_location' AND from_object='FunctionalOption.ФО'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(fo_to, "InformationRegister.Настройки");
    assert!(fo_path.ends_with("Resource.Значение"));

    // role_rights: только granted (Read), Posting=false отброшен.
    let rr: Vec<(String, String, String)> = {
        let mut s = conn
            .prepare(
                "SELECT role_name, object_name, right_name FROM role_rights ORDER BY right_name",
            )
            .unwrap();
        let rows = s
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        rows.map(|x| x.unwrap()).collect()
    };
    assert_eq!(
        rr,
        vec![(
            "Роль1".to_string(),
            "Document.РеализацияТоваровУслуг".to_string(),
            "Read".to_string()
        )]
    );

    // Идемпотентность: повторный полный прогон не плодит дубли.
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();
    let total: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM data_links WHERE link_kind IN \
             ('subsystem_content','exchange_plan_content','defined_type_content','functional_option_location')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        total,
        2 + 1 + 2 + 1,
        "config-level data_links после повтора"
    );
    let rr_total: i64 = conn
        .query_row("SELECT COUNT(*) FROM role_rights", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rr_total, 1, "role_rights после повтора");
}

/// Фикстура отчёта со свойством-ссылкой `<MainDataCompositionSchema>`: основная
/// схема компоновки данных лежит отдельным макетом, из кода её не берут.
const REPORT_MAIN_DCS: &str = r#"<?xml version="1.0"?>
<MetaDataObject xmlns:v8="http://v8.1c.ru/8.3/data/core">
  <Report uuid="root">
    <Properties>
      <Name>АнализПравДоступа</Name>
      <MainDataCompositionSchema>Report.АнализПравДоступа.Template.Макет</MainDataCompositionSchema>
    </Properties>
    <ChildObjects>
      <Template>Макет</Template>
    </ChildObjects>
  </Report>
</MetaDataObject>"#;

/// Цели рёбер `metadata_property` (свойства-ссылки шапки), по порядку.
fn metadata_property_targets(conn: &rusqlite::Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare(
            "SELECT to_object FROM data_links WHERE link_kind = 'metadata_property' \
             AND from_path = 'MainDataCompositionSchema' ORDER BY to_object",
        )
        .unwrap();
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
    rows.map(|r| r.unwrap()).collect()
}

/// Ссылка из свойства метаданных: `<MainDataCompositionSchema>` отчёта даёт
/// ребро `data_links` владелец → макет. Без него макет регламентированного
/// отчёта выглядел неиспользуемым: из кода его не берут. Правка свойства
/// переписывает ребро (инкремент), повторный полный прогон не плодит дубли.
#[test]
fn main_dcs_property_links_template() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects/></Configuration></MetaDataObject>"#,
    );
    let report = repo.join("Reports").join("АнализПравДоступа.xml");
    write(&report, REPORT_MAIN_DCS);

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    assert_eq!(
        metadata_property_targets(storage.conn()),
        vec!["Report.АнализПравДоступа.Template.Макет".to_string()],
        "свойство шапки должно дать ребро metadata_property"
    );

    // Правка свойства: цель ребра меняется, прежнее ребро не остаётся.
    write(
        &report,
        &REPORT_MAIN_DCS.replace(
            "Report.АнализПравДоступа.Template.Макет",
            "CommonTemplate.ОбщаяСхемаКомпоновкиДанных",
        ),
    );
    run_incremental_extras(&repo, &mut storage, &[report], &[]).unwrap();
    assert_eq!(
        metadata_property_targets(storage.conn()),
        vec!["CommonTemplate.ОбщаяСхемаКомпоновкиДанных".to_string()],
        "инкремент должен переписать ребро свойства, а не оставить старое"
    );

    // Повторный полный прогон идемпотентен.
    run_index_extras(&repo, &mut storage).unwrap();
    assert_eq!(
        metadata_property_targets(storage.conn()).len(),
        1,
        "ребро свойства не должно дублироваться"
    );
}

#[test]
fn incremental_rebuilds_metadata_refs_and_role_rights() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write_config_level_fixture(&repo);

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    // Снимок «эталона» — полный пересбор отдельной свежей БД.
    let cnt = |st: &mut Storage, sql: &str| -> i64 {
        st.conn().query_row(sql, [], |r| r.get(0)).unwrap()
    };
    let dl_sql = "SELECT COUNT(*) FROM data_links WHERE link_kind IN \
         ('subsystem_content','exchange_plan_content','defined_type_content','functional_option_location')";
    let rr_sql = "SELECT COUNT(*) FROM role_rights";

    // Меняем состав подсистемы (добавили объект) и право роли (добавили Posting=true).
    write(
        &repo.join("Subsystems").join("Продажи.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject xmlns:xr="x" xmlns:xsi="y"><Subsystem><Properties>
  <Name>Продажи</Name>
  <Content>
<xr:Item xsi:type="xr:MDObjectRef">Document.РеализацияТоваровУслуг</xr:Item>
<xr:Item xsi:type="xr:MDObjectRef">Catalog.Контрагенты</xr:Item>
<xr:Item xsi:type="xr:MDObjectRef">Catalog.Склады</xr:Item>
  </Content>
</Properties><ChildObjects/></Subsystem></MetaDataObject>"#,
    );
    write(
        &repo
            .join("Roles")
            .join("Роль1")
            .join("Ext")
            .join("Rights.xml"),
        r#"<?xml version="1.0"?>
<Rights xmlns="r"><object>
  <name>Document.РеализацияТоваровУслуг</name>
  <right><name>Read</name><value>true</value></right>
  <right><name>Posting</name><value>true</value></right>
</object></Rights>"#,
    );

    let changed = vec![
        repo.join("Subsystems").join("Продажи.xml"),
        repo.join("Roles")
            .join("Роль1")
            .join("Ext")
            .join("Rights.xml"),
    ];
    run_incremental_extras(&repo, &mut storage, &changed, &[]).unwrap();

    // Инкремент должен совпасть с полным пересбором с нуля — отдельная БД,
    // тот же (уже изменённый) репо.
    let tmp2 = TempDir::new().unwrap();
    let mut full = fresh_storage(&tmp2);
    run_index_extras(&repo, &mut full).unwrap();

    assert_eq!(
        cnt(&mut storage, dl_sql),
        3 + 1 + 2 + 1,
        "data_links после инкремента"
    );
    assert_eq!(cnt(&mut storage, rr_sql), 2, "role_rights после инкремента");
    assert_eq!(
        cnt(&mut storage, dl_sql),
        cnt(&mut full, dl_sql),
        "config data_links: инкремент != полный пересбор"
    );
    assert_eq!(
        cnt(&mut storage, rr_sql),
        cnt(&mut full, rr_sql),
        "role_rights: инкремент != полный пересбор"
    );
}

#[test]
fn fills_metadata_code_usages_from_bsl() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects/></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("CommonModules").join("М").join("Ext").join("Module.bsl"),
        "Процедура П()\n\tДок = Документы.РеализацияТоваровУслуг.СоздатьДокумент();\n\tТекст = \"ВЫБРАТЬ Ссылка ИЗ Документ.Заказ.Товары\";\nКонецПроцедуры",
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();
    let rows: Vec<(String, Option<String>, String, i64)> = {
        let mut s = conn
            .prepare("SELECT object_ref, member_path, usage_kind, line FROM metadata_code_usages ORDER BY line")
            .unwrap();
        s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    assert_eq!(
        rows,
        vec![
            (
                "Document.РеализацияТоваровУслуг".to_string(),
                None,
                "manager".to_string(),
                2
            ),
            (
                "Document.Заказ".to_string(),
                Some("Товары".to_string()),
                "query".to_string(),
                3
            ),
        ]
    );

    // file_path записан относительным с forward slash.
    let fp: String = conn
        .query_row(
            "SELECT DISTINCT file_path FROM metadata_code_usages",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fp, "CommonModules/М/Ext/Module.bsl");

    // Идемпотентность: повторный прогон не плодит дубли.
    run_index_extras(&repo, &mut storage).unwrap();
    let cnt: i64 = storage
        .conn()
        .query_row("SELECT COUNT(*) FROM metadata_code_usages", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(cnt, 2);
}

#[test]
fn fills_data_links_from_object_xml() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    // Configuration.xml нужен, чтобы index_data_links нашёл sub-root.
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Document>РеализацияТоваровУслуг</Document>
</ChildObjects></Configuration></MetaDataObject>"#,
    );
    // Объектный XML документа: реквизит шапки + ТЧ + примитив.
    write(
        &repo.join("Documents").join("РеализацияТоваровУслуг.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject xmlns:v8="http://v8.1c.ru/8.3/data/core">
  <Document uuid="root">
<Properties><Name>РеализацияТоваровУслуг</Name></Properties>
<ChildObjects>
  <Attribute uuid="a1"><Properties><Name>Контрагент</Name>
    <Type><v8:Type>cfg:CatalogRef.Контрагенты</v8:Type></Type>
  </Properties></Attribute>
  <Attribute uuid="a2"><Properties><Name>Сумма</Name>
    <Type><v8:Type>xs:decimal</v8:Type></Type>
  </Properties></Attribute>
  <TabularSection uuid="ts1"><Properties><Name>Товары</Name></Properties>
    <ChildObjects>
      <Attribute uuid="a3"><Properties><Name>Номенклатура</Name>
        <Type><v8:Type>cfg:CatalogRef.Номенклатура</v8:Type></Type>
      </Properties></Attribute>
    </ChildObjects>
  </TabularSection>
</ChildObjects>
  </Document>
</MetaDataObject>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();

    // Контрагент (attr) + Товары.Номенклатура (tabular_attr) = 2 ребра.
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM data_links WHERE repo = ?",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        count, 2,
        "ожидаем 2 ссылочных ребра (примитив Сумма пропущен)"
    );

    let (from_path, to_object, kind): (String, String, String) = conn
        .query_row(
            "SELECT from_path, to_object, link_kind FROM data_links \
             WHERE repo = ? AND from_object = 'Document.РеализацияТоваровУслуг' AND from_path = 'Контрагент'",
            params![REPO_DEFAULT],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(from_path, "Контрагент");
    assert_eq!(to_object, "Catalog.Контрагенты");
    assert_eq!(kind, "attr");

    // Реквизит табличной части.
    let tab_to: String = conn
        .query_row(
            "SELECT to_object FROM data_links WHERE repo = ? AND from_path = 'Товары.Номенклатура'",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tab_to, "Catalog.Номенклатура");
}

#[test]
fn data_links_idempotent() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Catalog>Тест</Catalog>
</ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("Catalogs").join("Тест.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject xmlns:v8="http://v8.1c.ru/8.3/data/core">
  <Catalog uuid="root"><ChildObjects>
<Attribute uuid="a1"><Properties><Name>Владелец</Name>
  <Type><v8:Type>cfg:CatalogRef.Организации</v8:Type></Type>
</Properties></Attribute>
  </ChildObjects></Catalog>
</MetaDataObject>"#,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    run_index_extras(&repo, &mut storage).unwrap();
    run_index_extras(&repo, &mut storage).unwrap();

    let count: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM data_links WHERE repo = ?",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1, "повторный run не должен плодить дубликаты рёбер");
}

// ── Эквивалентность инкрементального обновления полному пересбору ──────
//
// Главный приёмочный тест варианта A: после правки одного файла +
// run_incremental_extras итоговые таблицы должны совпасть с полным
// run_index_extras на той же конечной версии репо.

fn snapshot_pcg(conn: &rusqlite::Connection) -> Vec<(String, String, String)> {
    let mut v: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT caller_proc_key, callee_proc_name, call_type \
             FROM proc_call_graph WHERE repo = ?",
        )
        .unwrap()
        .query_map(params![REPO_DEFAULT], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    v.sort();
    v
}

/// Прямые рёбра графа с адресом (`''` — без адреса), отсортированные.
fn snapshot_direct_keys(conn: &rusqlite::Connection) -> Vec<(String, String, String)> {
    let mut v: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT caller_proc_key, callee_proc_name, IFNULL(callee_proc_key, '') \
             FROM proc_call_graph WHERE repo = ?1 AND call_type = 'direct'",
        )
        .unwrap()
        .query_map(params![REPO_DEFAULT], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    v.sort();
    v
}

fn snapshot_dl(conn: &rusqlite::Connection) -> Vec<(String, String, String, String)> {
    let mut v: Vec<(String, String, String, String)> = conn
        .prepare(
            "SELECT from_object, from_path, to_object, link_kind \
             FROM data_links WHERE repo = ?",
        )
        .unwrap()
        .query_map(params![REPO_DEFAULT], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    v.sort();
    v
}

fn snapshot_attrs(conn: &rusqlite::Connection) -> Vec<(String, Option<String>)> {
    let mut v: Vec<(String, Option<String>)> = conn
        .prepare("SELECT full_name, attributes_json FROM metadata_objects WHERE repo = ?")
        .unwrap()
        .query_map(params![REPO_DEFAULT], |r| {
            Ok((r.get(0)?, r.get::<_, Option<String>>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    v.sort();
    v
}

fn ensure_file(conn: &rusqlite::Connection, path: &str) -> i64 {
    conn.execute(
        "INSERT OR IGNORE INTO files (path, content_hash, language) VALUES (?, 'h', 'bsl')",
        params![path],
    )
    .unwrap();
    conn.query_row("SELECT id FROM files WHERE path = ?", params![path], |r| {
        r.get(0)
    })
    .unwrap()
}

fn set_calls(conn: &rusqlite::Connection, file_id: i64, edges: &[(&str, &str)]) {
    conn.execute("DELETE FROM calls WHERE file_id = ?", params![file_id])
        .unwrap();
    for (caller, callee) in edges {
        conn.execute(
            "INSERT INTO calls (file_id, caller, callee, line) VALUES (?, ?, ?, 1)",
            params![file_id, caller, callee],
        )
        .unwrap();
    }
}

fn set_func(conn: &rusqlite::Connection, file_id: i64, name: &str, args: &str) {
    conn.execute(
        "INSERT INTO functions (file_id, name, args) VALUES (?, ?, ?)",
        params![file_id, name, args],
    )
    .unwrap();
}

fn set_func_doc(conn: &rusqlite::Connection, file_id: i64, name: &str, args: &str, doc: &str) {
    conn.execute(
        "INSERT INTO functions (file_id, name, args, docstring) VALUES (?, ?, ?, ?)",
        params![file_id, name, args, doc],
    )
    .unwrap();
}

/// Сколько рёбер `caller → callee` привязано именно к `target` («путь::имя»).
fn bound_to(conn: &rusqlite::Connection, caller: &str, callee: &str, target: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM proc_call_graph \
         WHERE repo = ?1 AND call_type = 'direct' AND caller_proc_key = ?2 \
           AND callee_proc_name = ?3 AND callee_proc_key = ?4",
        params![REPO_DEFAULT, caller, callee, target],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn resolves_callee_keys_local_unique_export_and_null() {
    // Этап 4e: проверяем оба tier'а резолвера и честный NULL.
    let tmp = TempDir::new().unwrap();
    let st = fresh_storage(&tmp);
    let conn = st.conn();

    let p1 = "Documents/Реализация/Ext/ObjectModule.bsl";
    let p2 = "Documents/Поступление/Ext/ObjectModule.bsl";
    let util = "CommonModules/Util/Ext/Module.bsl";
    let a = "CommonModules/A/Ext/Module.bsl";
    let b = "CommonModules/B/Ext/Module.bsl";
    let f1 = ensure_file(conn, p1);
    let f2 = ensure_file(conn, p2);
    let fu = ensure_file(conn, util);
    let fa = ensure_file(conn, a);
    let fb = ensure_file(conn, b);

    // Процедуры: локальные (без Экспорт) + экспортные ('() Экспорт').
    set_func(conn, f1, "ОбработкаПроведения", "()");
    set_func(conn, f1, "МестныйПомощник", "()");
    set_func(conn, f2, "ОбработкаПроведения", "()");
    set_func(conn, fu, "ОбщийУникальный", "() Экспорт");
    set_func(conn, fa, "Дубликат", "() Экспорт");
    set_func(conn, fb, "Дубликат", "() Экспорт");

    set_calls(
        conn,
        f1,
        &[
            ("ОбработкаПроведения", "МестныйПомощник"), // локальный → резолв в p1
            ("ОбработкаПроведения", "ОбщийУникальный"), // уникальный экспорт → util
            ("ОбработкаПроведения", "Дубликат"),        // неоднозначный экспорт → NULL
            ("ОбработкаПроведения", "ВнешнийНеизвестный"), // не резолвится, не балласт → NULL
        ],
    );
    set_calls(conn, f2, &[("ОбработкаПроведения", "ДругойМетод")]);

    build_call_graph(conn).unwrap();

    // 1) Одноимённые caller разведены по файлам (Шаг 1).
    let callers: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT caller_proc_key FROM proc_call_graph \
             WHERE call_type='direct' ORDER BY caller_proc_key",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        callers.contains(&format!("{p1}::ОбработкаПроведения")),
        "caller из p1 несёт путь: {callers:?}"
    );
    assert!(
        callers.contains(&format!("{p2}::ОбработкаПроведения")),
        "caller из p2 несёт путь — одноимённые НЕ схлопнуты"
    );

    // callee_proc_key для ребра из p1 по имени callee.
    let key = |callee: &str| -> Option<String> {
        conn.query_row(
            "SELECT callee_proc_key FROM proc_call_graph \
             WHERE call_type='direct' AND caller_proc_key=?1 AND callee_proc_name=?2",
            params![format!("{p1}::ОбработкаПроведения"), callee],
            |r| r.get::<_, Option<String>>(0),
        )
        .unwrap()
    };

    // 2) Локальный вызов → адрес в файле вызывателя.
    assert_eq!(
        key("МестныйПомощник"),
        Some(format!("{p1}::МестныйПомощник"))
    );
    // 3) Уникальный экспорт → адрес единственного носителя.
    assert_eq!(
        key("ОбщийУникальный"),
        Some(format!("{util}::ОбщийУникальный"))
    );
    // 4) Неоднозначный экспорт (2 модуля) → честный NULL.
    assert_eq!(
        key("Дубликат"),
        None,
        "неоднозначный экспорт не должен привязываться"
    );
    // 5) Нерезолвимое имя (нет такой процедуры, не балласт) → NULL, ребро на месте.
    assert_eq!(
        key("ВнешнийНеизвестный"),
        None,
        "нерезолвимый вызов не привязывается"
    );
}

#[test]
fn metadata_collections_have_english_pairs() {
    // Каждой русской коллекции — английская: список делится пополам.
    let ru = METADATA_COLLECTIONS
        .iter()
        .filter(|c| !c.is_ascii())
        .count();
    let en = METADATA_COLLECTIONS.iter().filter(|c| c.is_ascii()).count();
    assert_eq!(ru, en, "у каждой коллекции метаданных две формы");
    for c in ["FilterCriteria", "DefinedTypes"] {
        assert!(METADATA_COLLECTIONS.contains(&c), "{c}");
    }
}

#[test]
fn prunes_platform_balast_keeps_real_and_resolved() {
    // Этап 4e-prune: балластное ребро (callee_proc_key NULL) удаляется;
    // реальное локальное ребро остаётся; имя из списка балласта, которое
    // РЕЗОЛВИЛОСЬ в реальную процедуру (callee_proc_key != NULL), сохраняется
    // (защита от коллизий имён по IS NULL).
    let tmp = TempDir::new().unwrap();
    let st = fresh_storage(&tmp);
    let conn = st.conn();

    let p1 = "Documents/Реализация/Ext/ObjectModule.bsl";
    let util = "CommonModules/Util/Ext/Module.bsl";
    let mod_c = "CommonModules/C/Ext/Module.bsl";
    let mod_d = "CommonModules/D/Ext/Module.bsl";
    let f1 = ensure_file(conn, p1);
    let fu = ensure_file(conn, util);
    let fc = ensure_file(conn, mod_c);
    let fd = ensure_file(conn, mod_d);

    set_func(conn, f1, "ОбработкаПроведения", "()");
    set_func(conn, f1, "МестныйПомощник", "()");
    // Экспортная процедура с именем, СОВПАДАЮЩИМ с балластным ("Найти"), уникальна.
    set_func(conn, fu, "Найти", "() Экспорт");
    // Балластное имя "Записать", экспортное НЕОДНОЗНАЧНО (2 модуля) → не резолвится.
    set_func(conn, fc, "Записать", "() Экспорт");
    set_func(conn, fd, "Записать", "() Экспорт");

    set_calls(
        conn,
        f1,
        &[
            ("ОбработкаПроведения", "Добавить"), // балласт, не экспорт, не резолв → удалить
            ("ОбработкаПроведения", "МестныйПомощник"), // реальное локальное → оставить
            ("ОбработкаПроведения", "Найти"),    // балластное ИМЯ, но резолвится → оставить
            ("ОбработкаПроведения", "Записать"), // балласт + экспорт-коллизия, NULL → оставить
        ],
    );

    build_call_graph(conn).unwrap();

    let exists = |callee: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM proc_call_graph \
             WHERE call_type='direct' AND caller_proc_key=?1 AND callee_proc_name=?2",
            params![format!("{p1}::ОбработкаПроведения"), callee],
            |r| r.get(0),
        )
        .unwrap()
    };

    assert_eq!(
        exists("Добавить"),
        0,
        "балластное ребро (не экспорт, не резолв) удаляется"
    );
    assert_eq!(
        exists("МестныйПомощник"),
        1,
        "реальное локальное ребро остаётся"
    );
    assert_eq!(
        exists("Найти"),
        1,
        "балластное ИМЯ, резолвленное в реальную процедуру, сохраняется (IS NULL guard)"
    );
    assert_eq!(
        exists("Записать"),
        1,
        "балластное ИМЯ, экспортное в конфиге неоднозначно (NULL), не отсеивается (collision guard)"
    );
}

#[test]
fn descriptor_delete_without_manifest_preserves_other_copy() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    let roots = vec![repo.join("base"), repo.join("extensions/E")];
    let xml = roots[0].join("Catalogs/Units.xml");
    let other = roots[1].join("Catalogs/Units.xml");
    for p in &roots {
        write(
            &p.join("Configuration.xml"),
            "<MetaDataObject><Configuration><ChildObjects><Catalog>Units</Catalog>\
             </ChildObjects></Configuration></MetaDataObject>",
        );
    }
    write(&xml, "<Catalog/>");
    write(&other, "<Catalog/>");
    let mut st = fresh_storage(&tmp);
    upsert_metadata_object(repo, st.conn(), &roots, &xml).unwrap();
    std::fs::remove_file(&xml).unwrap();
    run_incremental_extras(repo, &mut st, &[], &[xml]).unwrap();
    assert!(lookup_object_meta(st.conn(), "Catalog.Units").is_some());
    std::fs::remove_file(&other).unwrap();
    let listed = roots.iter().map(|p| p.join("Configuration.xml"));
    let listed: Vec<_> = listed.collect();
    for conf in &listed {
        write(conf, "<MetaDataObject><Configuration/></MetaDataObject>");
    }
    run_incremental_extras(repo, &mut st, &listed, &[other]).unwrap();
    assert!(lookup_object_meta(st.conn(), "Catalog.Units").is_none());
}

#[test]
fn resolves_callee_key_by_module_qualifier() {
    // Tier C (CORE B): склеенный вызов `Модуль.Метод` резолвится точно по
    // квалификатору общего модуля — даже если имя метода экспортно в ≥2
    // модулях (что Tier B оставлял бы честным NULL).
    let tmp = TempDir::new().unwrap();
    let st = fresh_storage(&tmp);
    let conn = st.conn();

    let caller = "Documents/Реализация/Ext/ObjectModule.bsl";
    let mod_a = "base/CommonModules/МодульА/Ext/Module.bsl";
    let mod_b = "base/CommonModules/МодульБ/Ext/Module.bsl";
    let fc = ensure_file(conn, caller);
    let fa = ensure_file(conn, mod_a);
    let fb = ensure_file(conn, mod_b);

    set_func(conn, fc, "ОбработкаПроведения", "()");
    // Одно и то же имя метода экспортно в ДВУХ общих модулях.
    set_func(conn, fa, "ОбщийМетод", "() Экспорт");
    set_func(conn, fb, "ОбщийМетод", "() Экспорт");

    set_calls(
        conn,
        fc,
        &[
            ("ОбработкаПроведения", "мОДУЛЬа.ОБЩИЙметод"),
            ("ОбработкаПроведения", "оБрАбОтКаПроведения"),
            ("ОбработкаПроведения", "МодульА.ОбщийМетод"), // → mod_a (квалификатор разводит коллизию)
            ("ОбработкаПроведения", "МодульБ.ОбщийМетод"), // → mod_b
            ("ОбработкаПроведения", "МодульА.НетТакого"),  // метода нет в А → NULL
            ("ОбработкаПроведения", "ЧужойМодуль.Метод"),  // квалификатор не общий модуль → NULL
        ],
    );

    build_call_graph(conn).unwrap();

    let key = |callee: &str| -> Option<String> {
        conn.query_row(
            "SELECT callee_proc_key FROM proc_call_graph \
             WHERE call_type='direct' AND caller_proc_key=?1 AND callee_proc_name=?2",
            params![format!("{caller}::ОбработкаПроведения"), callee],
            |r| r.get::<_, Option<String>>(0),
        )
        .unwrap()
    };

    // Коллизия имени разрешена квалификатором — точная привязка к нужному модулю.
    assert_eq!(
        key("мОДУЛЬа.ОБЩИЙметод"),
        Some(format!("{mod_a}::ОбщийМетод"))
    );
    assert_eq!(
        key("оБрАбОтКаПроведения"),
        Some(format!("{caller}::ОбработкаПроведения"))
    );
    assert_eq!(
        key("МодульА.ОбщийМетод"),
        Some(format!("{mod_a}::ОбщийМетод"))
    );
    assert_eq!(
        key("МодульБ.ОбщийМетод"),
        Some(format!("{mod_b}::ОбщийМетод"))
    );
    // An older graph could prune the mixed-case edge entirely.
    conn.execute(
        "DELETE FROM proc_call_graph WHERE callee_proc_name='мОДУЛЬа.ОБЩИЙметод'",
        [],
    )
    .unwrap();
    let aliases =
        crate::qualified_callers::resolved_callers(&st, "общийметод", &|p| p == mod_a).unwrap();
    assert_eq!(aliases.len(), 2);
    assert!(aliases.iter().any(|a| a.callee == "мОДУЛЬа.ОБЩИЙметод"));
    assert!(aliases.iter().all(|a| !a.callee.contains("МодульБ")));
    // Метода нет в модуле, но квалификатор = реальный модуль → щадим, NULL.
    assert_eq!(
        key("МодульА.НетТакого"),
        None,
        "несуществующий метод модуля не привязывается"
    );
    // Квалификатор — не общий модуль и не коллекция → трактуется как объектный
    // вызов и отсеивается пруном (строки больше нет).
    let exists_chuzhoy: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM proc_call_graph \
             WHERE call_type='direct' AND caller_proc_key=?1 AND callee_proc_name=?2",
            params![
                format!("{caller}::ОбработкаПроведения"),
                "ЧужойМодуль.Метод"
            ],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        exists_chuzhoy, 0,
        "вызов с неизвестным квалификатором отсеян пруном объектных вызовов"
    );
}

#[test]
fn resolves_callee_keys_in_edt_layout() {
    // Выгрузка 1C:EDT кладёт модули без каталога Ext: общий модуль —
    // `CommonModules/<Имя>/Module.bsl`, менеджер — `<Тип>/<Объект>/ManagerModule.bsl`.
    // Раньше обе карты резолва строились по путям формата Конфигуратора и для
    // EDT оставались пустыми: квалифицированные вызовы не получали адреса, а
    // затем вырезались отсевом как «методы локального объекта» (E-8).
    let tmp = TempDir::new().unwrap();
    let st = fresh_storage(&tmp);
    let conn = st.conn();

    let caller = "src/Documents/Реализация/ObjectModule.bsl";
    let common = "src/CommonModules/МодульА/Module.bsl";
    let manager = "src/Catalogs/Контрагенты/ManagerModule.bsl";
    let fc = ensure_file(conn, caller);
    let fm = ensure_file(conn, common);
    let fg = ensure_file(conn, manager);

    set_func(conn, fc, "ОбработкаПроведения", "()");
    set_func(conn, fm, "ОбщийМетод", "() Экспорт");
    set_func(conn, fg, "МетодМенеджера", "() Экспорт");

    set_calls(
        conn,
        fc,
        &[
            ("ОбработкаПроведения", "МодульА.ОбщийМетод"),
            (
                "ОбработкаПроведения",
                "Справочники.Контрагенты.МетодМенеджера",
            ),
        ],
    );

    build_call_graph(conn).unwrap();

    let key = |callee: &str| -> Option<Option<String>> {
        conn.query_row(
            "SELECT callee_proc_key FROM proc_call_graph                  WHERE call_type='direct' AND caller_proc_key=?1 AND callee_proc_name=?2",
            params![format!("{caller}::ОбработкаПроведения"), callee],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
    };

    assert_eq!(
        key("МодульА.ОбщийМетод"),
        Some(Some(format!("{common}::ОбщийМетод"))),
        "вызов общего модуля в раскладке EDT обязан сохраниться и получить адрес"
    );
    assert_eq!(
        key("Справочники.Контрагенты.МетодМенеджера"),
        Some(Some(format!("{manager}::МетодМенеджера"))),
        "вызов менеджер-модуля в раскладке EDT обязан получить адрес"
    );
}

#[test]
fn prunes_glued_object_method_but_keeps_resolved_module_call() {
    // CORE B: у склеенных имён балласт отсеивается по методу-ПОСЛЕ-точки
    // (`Объект.Добавить` → `Добавить`); реальный вызов общего модуля,
    // резолвленный Tier C, при этом сохраняется (IS NULL guard).
    let tmp = TempDir::new().unwrap();
    let st = fresh_storage(&tmp);
    let conn = st.conn();

    let caller = "Documents/Реализация/Ext/ObjectModule.bsl";
    let cmod = "base/CommonModules/ОбщегоНазначения/Ext/Module.bsl";
    let fc = ensure_file(conn, caller);
    let fm = ensure_file(conn, cmod);

    set_func(conn, fc, "ОбработкаПроведения", "()");
    set_func(conn, fm, "РеальныйМетод", "() Экспорт");

    set_calls(
        conn,
        fc,
        &[
            ("ОбработкаПроведения", "Объект.Добавить"), // балласт по методу → удалить
            ("ОбработкаПроведения", "ОбщегоНазначения.РеальныйМетод"), // Tier C резолв → оставить
        ],
    );

    build_call_graph(conn).unwrap();

    let exists = |callee: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM proc_call_graph \
             WHERE call_type='direct' AND caller_proc_key=?1 AND callee_proc_name=?2",
            params![format!("{caller}::ОбработкаПроведения"), callee],
            |r| r.get(0),
        )
        .unwrap()
    };

    assert_eq!(
        exists("Объект.Добавить"),
        0,
        "склеенный балласт отсеивается по методу-после-точки"
    );
    assert_eq!(
        exists("ОбщегоНазначения.РеальныйМетод"),
        1,
        "резолвленный вызов общего модуля сохраняется"
    );
}

#[test]
fn prunes_object_calls_protects_modules_collections_chains() {
    // CORE B прун по квалификатору: режем `Объект.Метод` (квалификатор —
    // переменная), но щадим общие модули, коллекции метаданных и цепочки.
    let tmp = TempDir::new().unwrap();
    let st = fresh_storage(&tmp);
    let conn = st.conn();

    let caller = "Documents/Реализация/Ext/ObjectModule.bsl";
    let cmod = "base/CommonModules/ОбщегоНазначения/Ext/Module.bsl";
    let fc = ensure_file(conn, caller);
    let fm = ensure_file(conn, cmod);
    set_func(conn, fc, "ОбработкаПроведения", "()");
    set_func(conn, fm, "РеальныйМетод", "() Экспорт");
    // Менеджер-модуль справочника с ЮЗЕР-экспортным методом.
    let mgr = "base/Catalogs/Контрагенты/Ext/ManagerModule.bsl";
    let fmgr = ensure_file(conn, mgr);
    set_func(conn, fmgr, "СоздатьПоНаименованию", "() Экспорт");

    set_calls(
        conn,
        fc,
        &[
            ("ОбработкаПроведения", "Объект.ПроизвольныйМетод"), // объект (1 точка) → удалить
            ("ОбработкаПроведения", "Запрос.ВыполнитьПакет"),    // объект (1 точка) → удалить
            ("ОбработкаПроведения", "Запрос.Поле.Значение"), // объектная цепочка (2 точки) → удалить
            ("ОбработкаПроведения", "ОбщегоНазначения.РеальныйМетод"), // модуль (Tier C) → оставить
            ("ОбработкаПроведения", "ОбщегоНазначения.НетТакого"), // модуль, метод не экспортен → NULL, щадим
            ("ОбработкаПроведения", "Справочники.НайтиПоНаименованию"), // коллекция (1 точка) → щадим
            (
                "ОбработкаПроведения",
                "Справочники.Контрагенты.СоздатьПоНаименованию",
            ), // менеджер (Tier D) → резолв
            (
                "ОбработкаПроведения",
                "Справочники.Контрагенты.ПустаяСсылка",
            ), // платформенный метод менеджера → удалить
        ],
    );

    build_call_graph(conn).unwrap();

    let exists = |callee: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM proc_call_graph \
             WHERE call_type='direct' AND caller_proc_key=?1 AND callee_proc_name=?2",
            params![format!("{caller}::ОбработкаПроведения"), callee],
            |r| r.get(0),
        )
        .unwrap()
    };
    let key = |callee: &str| -> Option<String> {
        conn.query_row(
            "SELECT callee_proc_key FROM proc_call_graph \
             WHERE call_type='direct' AND caller_proc_key=?1 AND callee_proc_name=?2",
            params![format!("{caller}::ОбработкаПроведения"), callee],
            |r| r.get::<_, Option<String>>(0),
        )
        .unwrap()
    };

    assert_eq!(
        exists("Объект.ПроизвольныйМетод"),
        0,
        "объектный вызов (1 точка) отсеян"
    );
    assert_eq!(
        exists("Запрос.ВыполнитьПакет"),
        0,
        "объектный вызов (1 точка) отсеян"
    );
    assert_eq!(
        exists("Запрос.Поле.Значение"),
        0,
        "объектная цепочка (2 точки) отсеяна"
    );
    assert_eq!(
        exists("ОбщегоНазначения.РеальныйМетод"),
        1,
        "общий модуль (резолв) сохранён"
    );
    assert_eq!(
        exists("ОбщегоНазначения.НетТакого"),
        1,
        "имя общего модуля щадим даже при NULL"
    );
    assert_eq!(
        exists("Справочники.НайтиПоНаименованию"),
        1,
        "коллекция (1 точка) сохранена"
    );
    assert_eq!(
        key("Справочники.Контрагенты.СоздатьПоНаименованию"),
        Some(format!("{mgr}::СоздатьПоНаименованию")),
        "менеджер-вызов резолвлен в ManagerModule (Tier D)"
    );
    assert_eq!(
        exists("Справочники.Контрагенты.ПустаяСсылка"),
        0,
        "платформенный метод менеджера отсеян"
    );
}

#[test]
fn incremental_object_xml_matches_full() {
    let cfg = r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Document>Реализация</Document>
</ChildObjects></Configuration></MetaDataObject>"#;
    let doc_v1 = r#"<?xml version="1.0"?>
<MetaDataObject xmlns:v8="http://v8.1c.ru/8.3/data/core">
  <Document uuid="root"><Properties><Name>Реализация</Name></Properties>
<ChildObjects>
  <Attribute uuid="a1"><Properties><Name>Контрагент</Name>
    <Type><v8:Type>cfg:CatalogRef.Контрагенты</v8:Type></Type>
  </Properties></Attribute>
</ChildObjects>
  </Document>
</MetaDataObject>"#;
    // v2: реквизит переименован + сменил тип ссылки + добавлен второй.
    let doc_v2 = r#"<?xml version="1.0"?>
<MetaDataObject xmlns:v8="http://v8.1c.ru/8.3/data/core">
  <Document uuid="root"><Properties><Name>Реализация</Name></Properties>
<ChildObjects>
  <Attribute uuid="a1"><Properties><Name>Партнёр</Name>
    <Type><v8:Type>cfg:CatalogRef.Организации</v8:Type></Type>
  </Properties></Attribute>
  <Attribute uuid="a2"><Properties><Name>Склад</Name>
    <Type><v8:Type>cfg:CatalogRef.Склады</v8:Type></Type>
  </Properties></Attribute>
</ChildObjects>
  </Document>
</MetaDataObject>"#;

    // truth: репо сразу в версии v2, полный пересбор.
    let tmp_t = TempDir::new().unwrap();
    let repo_t = tmp_t.path().join("repo");
    write(&repo_t.join("Configuration.xml"), cfg);
    write(&repo_t.join("Documents").join("Реализация.xml"), doc_v2);
    let mut st_t = fresh_storage(&tmp_t);
    run_index_extras(&repo_t, &mut st_t).unwrap();

    // incr: репо v1 → полный пересбор → правка XML на v2 → инкремент.
    let tmp_i = TempDir::new().unwrap();
    let repo_i = tmp_i.path().join("repo");
    write(&repo_i.join("Configuration.xml"), cfg);
    let doc_path = repo_i.join("Documents").join("Реализация.xml");
    write(&doc_path, doc_v1);
    let mut st_i = fresh_storage(&tmp_i);
    run_index_extras(&repo_i, &mut st_i).unwrap();
    write(&doc_path, doc_v2);
    run_incremental_extras(&repo_i, &mut st_i, std::slice::from_ref(&doc_path), &[]).unwrap();

    assert_eq!(
        snapshot_dl(st_i.conn()),
        snapshot_dl(st_t.conn()),
        "data_links после инкремента != полному пересбору"
    );
    assert_eq!(
        snapshot_attrs(st_i.conn()),
        snapshot_attrs(st_t.conn()),
        "attributes_json после инкремента != полному пересбору"
    );
}

// ── Уход заимствователя / изменение копии расширения: data_links должны
//    строиться слиянием по копиям (симметрично bulk index_data_links) ──────
//
// Общий фикстур: база Catalog.Контрагенты с реквизитом-ссылкой ОсновнойГород
// → Catalog.Города; EF_A заимствует Контрагенты (Adopted) с ДОБАВЛЕННЫМ своим
// реквизитом ДопРегион → Catalog.Регионы. Полный индекс даёт ДВА ребра:
// Контрагенты→Города (база) и Контрагенты→Регионы (расширение).
fn write_borrow_repo(repo: &Path) {
    write(
        &repo.join("base").join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Контрагенты</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("Catalogs").join("Контрагенты.xml"),
        r#"<MetaDataObject xmlns:v8="http://v8.1c.ru/8.3/data/core">
  <Catalog uuid="root"><Properties><Name>Контрагенты</Name></Properties>
<ChildObjects>
  <Attribute uuid="a1"><Properties><Name>ОсновнойГород</Name>
    <Type><v8:Type>cfg:CatalogRef.Города</v8:Type></Type>
  </Properties></Attribute>
</ChildObjects>
  </Catalog>
</MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions><Metadata name="Catalog.Контрагенты" id="k1" configVersion="v1"/></ConfigVersions></ConfigDumpInfo>"#,
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Контрагенты</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Catalogs")
            .join("Контрагенты.xml"),
        r#"<MetaDataObject xmlns:v8="http://v8.1c.ru/8.3/data/core">
  <Catalog uuid="root"><Properties><Name>Контрагенты</Name><ObjectBelonging>Adopted</ObjectBelonging></Properties>
<ChildObjects>
  <Attribute uuid="b1"><Properties><Name>ДопРегион</Name>
    <Type><v8:Type>cfg:CatalogRef.Регионы</v8:Type></Type>
  </Properties></Attribute>
</ChildObjects>
  </Catalog>
</MetaDataObject>"#,
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions><Metadata name="Catalog.Контрагенты" id="k1" configVersion="v1"/></ConfigVersions></ConfigDumpInfo>"#,
    );
}

// Снять заимствование EF_A: удалить его копию объекта с диска, опись — пустая
// (расширение выжило, но заимствует пусто). Возвращает (путь_описи, путь_копии).
fn drop_ef_a_borrow(repo: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let copy = repo
        .join("extensions")
        .join("EF_A")
        .join("Catalogs")
        .join("Контрагенты.xml");
    let _ = std::fs::remove_file(&copy);
    let dump = repo
        .join("extensions")
        .join("EF_A")
        .join("ConfigDumpInfo.xml");
    write(
        &dump,
        r#"<ConfigDumpInfo><ConfigVersions></ConfigVersions></ConfigDumpInfo>"#,
    );
    (dump, copy)
}

#[test]
fn incremental_borrower_drop_keeps_data_links() {
    // Уход заимствователя, delete-событие копии ДОСТАВЛЕНО. Дефект: пофайловый
    // update_data_links_for_object по удалённой копии сносит ВСЕ рёбра объекта
    // (в т.ч. базовое) и не переразбирает (файла нет) → data_links пуст.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write_borrow_repo(&repo);
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let (dump, copy) = drop_ef_a_borrow(&repo);
    run_incremental_extras(&repo, &mut storage, &[dump], &[copy]).unwrap();

    // Эталон: финальное состояние (только база) с нуля.
    let tmp_t = TempDir::new().unwrap();
    let repo_t = tmp_t.path().join("repo");
    write_borrow_repo(&repo_t);
    drop_ef_a_borrow(&repo_t);
    let mut st_t = fresh_storage(&tmp_t);
    run_index_extras(&repo_t, &mut st_t).unwrap();

    assert_eq!(
        snapshot_dl(storage.conn()),
        snapshot_dl(st_t.conn()),
        "data_links после ухода заимствователя (delete доставлен) != полному пересбору"
    );
    assert_eq!(
        snapshot_attrs(storage.conn()),
        snapshot_attrs(st_t.conn()),
        "attributes_json != полному пересбору"
    );
}

#[test]
fn incremental_borrower_drop_opis_only_keeps_data_links() {
    // Уход заимствователя, delete-событие копии ПОТЕРЯНО watcher-ом: в пачке
    // только MODIFY описи расширения. Дефект: remerge_object (по опись-событию)
    // сейчас data_links не трогает → EF_A-ребро остаётся фантомом.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write_borrow_repo(&repo);
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let (dump, _copy) = drop_ef_a_borrow(&repo); // копия удалена с диска, но события delete нет
    run_incremental_extras(&repo, &mut storage, &[dump], &[]).unwrap();

    let tmp_t = TempDir::new().unwrap();
    let repo_t = tmp_t.path().join("repo");
    write_borrow_repo(&repo_t);
    drop_ef_a_borrow(&repo_t);
    let mut st_t = fresh_storage(&tmp_t);
    run_index_extras(&repo_t, &mut st_t).unwrap();

    assert_eq!(
        snapshot_dl(storage.conn()),
        snapshot_dl(st_t.conn()),
        "data_links после ухода заимствователя (delete потерян) != полному пересбору"
    );
}

#[test]
fn incremental_borrower_drop_rebuilds_metadata_modules() {
    // Уход заимствователя: EF_A-копия объекта удалена + опись EF_A пуста, но
    // .bsl-модуль копии остаётся на диске сиротой. Дефект (до фикса):
    // remerge_object не трогал metadata_modules → строка модуля EF_A
    // (со своим config_version) остаётся, расходясь с полным reindex, где
    // модуль-сирота отсеивается (owner XML удалён). Фикс: remerge пере-собирает
    // модули объекта (DELETE + обход roots). Пойман федеративным smoke на типовой торговой конфигурации.
    fn write_repo(repo: &Path) {
        write(
            &repo.join("base").join("Configuration.xml"),
            r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Контрагенты</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
        );
        write(
            &repo.join("base").join("Catalogs").join("Контрагенты.xml"),
            r#"<MetaDataObject><Catalog uuid="cbase"><Properties><Name>Контрагенты</Name></Properties></Catalog></MetaDataObject>"#,
        );
        write(
            &repo
                .join("base")
                .join("Catalogs")
                .join("Контрагенты")
                .join("Ext")
                .join("ManagerModule.bsl"),
            "Процедура П() Экспорт\nКонецПроцедуры",
        );
        write(
            &repo.join("base").join("ConfigDumpInfo.xml"),
            r#"<ConfigDumpInfo><ConfigVersions><Metadata name="Catalog.Контрагенты" id="cbase" configVersion="VER-base"/></ConfigVersions></ConfigDumpInfo>"#,
        );
        write(
            &repo
                .join("extensions")
                .join("EF_A")
                .join("Configuration.xml"),
            r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Контрагенты</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
        );
        write(
            &repo
                .join("extensions")
                .join("EF_A")
                .join("Catalogs")
                .join("Контрагенты.xml"),
            r#"<MetaDataObject><Catalog uuid="cbase"><Properties><Name>Контрагенты</Name><ObjectBelonging>Adopted</ObjectBelonging></Properties></Catalog></MetaDataObject>"#,
        );
        write(
            &repo
                .join("extensions")
                .join("EF_A")
                .join("Catalogs")
                .join("Контрагенты")
                .join("Ext")
                .join("ManagerModule.bsl"),
            "Процедура П() Экспорт\nКонецПроцедуры",
        );
        write(
            &repo
                .join("extensions")
                .join("EF_A")
                .join("ConfigDumpInfo.xml"),
            r#"<ConfigDumpInfo><ConfigVersions><Metadata name="Catalog.Контрагенты" id="cbase" configVersion="VER-ext"/></ConfigVersions></ConfigDumpInfo>"#,
        );
    }
    let snap_mods = |st: &Storage| -> Vec<(String, String, Option<String>, String)> {
        st.conn()
            .prepare(
                "SELECT full_name, object_name, config_version, extension_name \
                 FROM metadata_modules WHERE repo=? ORDER BY full_name, extension_name",
            )
            .unwrap()
            .query_map(params![REPO_DEFAULT], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
    };

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write_repo(&repo);
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    // уход: удалить EF_A-копию объекта + опустошить опись EF_A; .bsl-модуль остаётся
    let copy = repo
        .join("extensions")
        .join("EF_A")
        .join("Catalogs")
        .join("Контрагенты.xml");
    std::fs::remove_file(&copy).unwrap();
    let dump = repo
        .join("extensions")
        .join("EF_A")
        .join("ConfigDumpInfo.xml");
    write(
        &dump,
        r#"<ConfigDumpInfo><ConfigVersions></ConfigVersions></ConfigDumpInfo>"#,
    );
    run_incremental_extras(&repo, &mut storage, &[dump], &[copy]).unwrap();

    // эталон: полный пересбор финального состояния (только база)
    let tmp_t = TempDir::new().unwrap();
    let repo_t = tmp_t.path().join("repo");
    write_repo(&repo_t);
    std::fs::remove_file(
        repo_t
            .join("extensions")
            .join("EF_A")
            .join("Catalogs")
            .join("Контрагенты.xml"),
    )
    .unwrap();
    write(
        &repo_t
            .join("extensions")
            .join("EF_A")
            .join("ConfigDumpInfo.xml"),
        r#"<ConfigDumpInfo><ConfigVersions></ConfigVersions></ConfigDumpInfo>"#,
    );
    let mut st_t = fresh_storage(&tmp_t);
    run_index_extras(&repo_t, &mut st_t).unwrap();

    assert_eq!(
        snap_mods(&storage),
        snap_mods(&st_t),
        "metadata_modules после ухода заимствователя != полному пересбору"
    );
}

#[test]
fn incremental_ext_copy_change_keeps_base_data_links() {
    // Изменена ТОЛЬКО копия расширения (объект жив в базе и в EF_A). Дефект:
    // update_data_links_for_object по копии EF_A сносит все рёбра и разбирает
    // только EF_A → базовое ребро Контрагенты→Города теряется.
    let modified_ef_copy = r#"<MetaDataObject xmlns:v8="http://v8.1c.ru/8.3/data/core">
  <Catalog uuid="root"><Properties><Name>Контрагенты</Name><ObjectBelonging>Adopted</ObjectBelonging></Properties>
<ChildObjects>
  <Attribute uuid="b1"><Properties><Name>ДопОкруг</Name>
    <Type><v8:Type>cfg:CatalogRef.Округа</v8:Type></Type>
  </Properties></Attribute>
</ChildObjects>
  </Catalog>
</MetaDataObject>"#;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write_borrow_repo(&repo);
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let ef_copy = repo
        .join("extensions")
        .join("EF_A")
        .join("Catalogs")
        .join("Контрагенты.xml");
    write(&ef_copy, modified_ef_copy);
    run_incremental_extras(&repo, &mut storage, &[ef_copy], &[]).unwrap();

    let tmp_t = TempDir::new().unwrap();
    let repo_t = tmp_t.path().join("repo");
    write_borrow_repo(&repo_t);
    write(
        &repo_t
            .join("extensions")
            .join("EF_A")
            .join("Catalogs")
            .join("Контрагенты.xml"),
        modified_ef_copy,
    );
    let mut st_t = fresh_storage(&tmp_t);
    run_index_extras(&repo_t, &mut st_t).unwrap();

    assert_eq!(
        snapshot_dl(storage.conn()),
        snapshot_dl(st_t.conn()),
        "data_links после изменения копии расширения != полному пересбору (базовое ребро потеряно?)"
    );
    assert_eq!(
        snapshot_attrs(storage.conn()),
        snapshot_attrs(st_t.conn()),
        "attributes_json != полному пересбору"
    );
}

#[test]
fn incremental_massive_object_change_matches_full() {
    // Масштаб: N объектов кольцом ссылок в базе, все заимствованы EF_A с
    // добавленным реквизитом. Массивная пачка: все базовые файлы меняют реф
    // (кольцо 1→2) + сняты ВСЕ заимствования (удалены копии EF_A). Единый путь
    // должен построчно сойтись к полному пересбору финального состояния.
    const N: usize = 60;

    fn base_obj_xml(i: usize, to: usize) -> String {
        format!(
            "<MetaDataObject xmlns:v8=\"http://v8.1c.ru/8.3/data/core\">\n\
             <Catalog uuid=\"r{i}\"><Properties><Name>Спр{i}</Name></Properties>\n\
             <ChildObjects><Attribute uuid=\"a{i}\"><Properties><Name>Реф</Name>\n\
             <Type><v8:Type>cfg:CatalogRef.Спр{to}</v8:Type></Type>\n\
             </Properties></Attribute></ChildObjects></Catalog></MetaDataObject>"
        )
    }

    // Собрать репо: base с реф-сдвигом ref_shift; borrow=true → EF_A заимствует
    // все объекты (Adopted) с реквизитом-ссылкой на Спр{(i+2)%N}.
    fn build(repo: &Path, borrow: bool, ref_shift: usize) {
        let mut base_children = String::new();
        let mut base_dump = String::from("<ConfigDumpInfo><ConfigVersions>");
        for i in 0..N {
            base_children.push_str(&format!("<Catalog>Спр{i}</Catalog>"));
            base_dump.push_str(&format!(
                "<Metadata name=\"Catalog.Спр{i}\" id=\"c{i}\" configVersion=\"v1\"/>"
            ));
            write(
                &repo
                    .join("base")
                    .join("Catalogs")
                    .join(format!("Спр{i}.xml")),
                &base_obj_xml(i, (i + ref_shift) % N),
            );
        }
        base_dump.push_str("</ConfigVersions></ConfigDumpInfo>");
        write(
            &repo.join("base").join("Configuration.xml"),
            &format!("<MetaDataObject><Configuration><ChildObjects>{base_children}</ChildObjects></Configuration></MetaDataObject>"),
        );
        write(&repo.join("base").join("ConfigDumpInfo.xml"), &base_dump);

        if borrow {
            let mut ef_children = String::new();
            let mut ef_dump = String::from("<ConfigDumpInfo><ConfigVersions>");
            for i in 0..N {
                ef_children.push_str(&format!("<Catalog>Спр{i}</Catalog>"));
                ef_dump.push_str(&format!(
                    "<Metadata name=\"Catalog.Спр{i}\" id=\"c{i}\" configVersion=\"v1\"/>"
                ));
                let to = (i + 2) % N;
                write(
                    &repo.join("extensions").join("EF_A").join("Catalogs").join(format!("Спр{i}.xml")),
                    &format!(
                        "<MetaDataObject xmlns:v8=\"http://v8.1c.ru/8.3/data/core\">\n\
                         <Catalog uuid=\"r{i}\"><Properties><Name>Спр{i}</Name><ObjectBelonging>Adopted</ObjectBelonging></Properties>\n\
                         <ChildObjects><Attribute uuid=\"e{i}\"><Properties><Name>ЭкстРеф</Name>\n\
                         <Type><v8:Type>cfg:CatalogRef.Спр{to}</v8:Type></Type>\n\
                         </Properties></Attribute></ChildObjects></Catalog></MetaDataObject>"
                    ),
                );
            }
            ef_dump.push_str("</ConfigVersions></ConfigDumpInfo>");
            write(
                &repo.join("extensions").join("EF_A").join("Configuration.xml"),
                &format!("<MetaDataObject><Configuration><ChildObjects>{ef_children}</ChildObjects></Configuration></MetaDataObject>"),
            );
            write(
                &repo
                    .join("extensions")
                    .join("EF_A")
                    .join("ConfigDumpInfo.xml"),
                &ef_dump,
            );
        } else {
            write(
                &repo
                    .join("extensions")
                    .join("EF_A")
                    .join("Configuration.xml"),
                r#"<MetaDataObject><Configuration><ChildObjects></ChildObjects></Configuration></MetaDataObject>"#,
            );
            write(
                &repo
                    .join("extensions")
                    .join("EF_A")
                    .join("ConfigDumpInfo.xml"),
                r#"<ConfigDumpInfo><ConfigVersions></ConfigVersions></ConfigDumpInfo>"#,
            );
        }
    }

    // Эталон: финальное состояние (реф-сдвиг 2, заимствование снято).
    let tmp_t = TempDir::new().unwrap();
    let repo_t = tmp_t.path().join("repo");
    build(&repo_t, false, 2);
    let mut st_t = fresh_storage(&tmp_t);
    run_index_extras(&repo_t, &mut st_t).unwrap();

    // Инкремент: исходное (сдвиг 1, всё заимствовано) → полный индекс → массивная пачка.
    let tmp_i = TempDir::new().unwrap();
    let repo_i = tmp_i.path().join("repo");
    build(&repo_i, true, 1);
    let mut st_i = fresh_storage(&tmp_i);
    run_index_extras(&repo_i, &mut st_i).unwrap();

    let mut changed: Vec<std::path::PathBuf> = Vec::new();
    let mut deleted: Vec<std::path::PathBuf> = Vec::new();
    for i in 0..N {
        let p = repo_i
            .join("base")
            .join("Catalogs")
            .join(format!("Спр{i}.xml"));
        write(&p, &base_obj_xml(i, (i + 2) % N)); // база: реф-сдвиг 1→2
        changed.push(p);
        let c = repo_i
            .join("extensions")
            .join("EF_A")
            .join("Catalogs")
            .join(format!("Спр{i}.xml"));
        std::fs::remove_file(&c).unwrap(); // снять заимствование: удалить копию
        deleted.push(c);
    }
    write(
        &repo_i
            .join("extensions")
            .join("EF_A")
            .join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects></ChildObjects></Configuration></MetaDataObject>"#,
    );
    let ef_dump = repo_i
        .join("extensions")
        .join("EF_A")
        .join("ConfigDumpInfo.xml");
    write(
        &ef_dump,
        r#"<ConfigDumpInfo><ConfigVersions></ConfigVersions></ConfigDumpInfo>"#,
    );
    changed.push(ef_dump);

    run_incremental_extras(&repo_i, &mut st_i, &changed, &deleted).unwrap();

    assert_eq!(
        snapshot_dl(st_i.conn()),
        snapshot_dl(st_t.conn()),
        "data_links после массивной пачки != полному пересбору"
    );
    assert_eq!(
        snapshot_attrs(st_i.conn()),
        snapshot_attrs(st_t.conn()),
        "attributes_json после массивной пачки != полному пересбору"
    );
}

#[test]
fn incremental_call_graph_direct_matches_full() {
    // Репо с подпиской и формой — проверяем, что инкремент .bsl
    // пересобирает только слой direct и НЕ затирает subscription/form_event.
    let cfg = r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Document>Реализация</Document>
</ChildObjects></Configuration></MetaDataObject>"#;
    let sub = r#"<?xml version="1.0"?>
<MetaDataObject>
  <EventSubscription><Properties>
<Name>Подписка1</Name>
<Source><Type><v8:Type>cfg:DocumentRef.Реализация</v8:Type></Type></Source>
<Event>ПриЗаписи</Event>
<Handler>ОбщийМодуль.Обработчик</Handler>
  </Properties></EventSubscription>
</MetaDataObject>"#;
    let form = r#"<?xml version="1.0"?>
<Form><Events>
  <Event name="ПриОткрытии">ПриОткрытииСервер</Event>
</Events></Form>"#;

    let build = |tmp: &TempDir| -> (std::path::PathBuf, Storage) {
        let repo = tmp.path().join("repo");
        write(&repo.join("Configuration.xml"), cfg);
        write(&repo.join("EventSubscriptions").join("Подписка1.xml"), sub);
        write(
            &repo
                .join("Documents")
                .join("Реализация")
                .join("Forms")
                .join("ФормаДокумента")
                .join("Ext")
                .join("Form.xml"),
            form,
        );
        (repo, fresh_storage(tmp))
    };

    // truth: calls = v2, полный пересбор.
    let tmp_t = TempDir::new().unwrap();
    let (repo_t, mut st_t) = build(&tmp_t);
    let fid_t = ensure_file(st_t.conn(), "Documents/Реализация/Ext/ObjectModule.bsl");
    set_calls(
        st_t.conn(),
        fid_t,
        &[("ПриЗаписи", "ВыполнитьC"), ("ПриЗаписи", "Общее")],
    );
    run_index_extras(&repo_t, &mut st_t).unwrap();

    // incr: calls = v1 → полный пересбор → правка .bsl (calls → v2) → инкремент.
    let tmp_i = TempDir::new().unwrap();
    let (repo_i, mut st_i) = build(&tmp_i);
    let fid_i = ensure_file(st_i.conn(), "Documents/Реализация/Ext/ObjectModule.bsl");
    set_calls(
        st_i.conn(),
        fid_i,
        &[("ПриЗаписи", "ВыполнитьB"), ("ПриЗаписи", "Общее")],
    );
    run_index_extras(&repo_i, &mut st_i).unwrap();
    set_calls(
        st_i.conn(),
        fid_i,
        &[("ПриЗаписи", "ВыполнитьC"), ("ПриЗаписи", "Общее")],
    );
    let bsl_path = repo_i
        .join("Documents")
        .join("Реализация")
        .join("Ext")
        .join("ObjectModule.bsl");
    run_incremental_extras(&repo_i, &mut st_i, &[bsl_path], &[]).unwrap();

    assert_eq!(
        snapshot_pcg(st_i.conn()),
        snapshot_pcg(st_t.conn()),
        "proc_call_graph после инкремента .bsl != полному пересбору"
    );
}

#[test]
fn incremental_call_graph_multifile_batch_matches_full() {
    // Батч из ДВУХ .bsl за один run_incremental_extras: два общих модуля
    // кросс-ссылаются экспортными методами (`МодульА.ПроцА` ↔ `МодульБ.ПроцБ`).
    // После рефакторинга резолв callee_proc_key идёт ОДИН раз на батч (а не
    // пофайлово) — проверяем, что итоговый proc_call_graph совпадает с полным
    // пересбором, и что обе кросс-ссылки резолвнуты в адреса общих модулей.
    let cfg = r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects></ChildObjects></Configuration></MetaDataObject>"#;
    let pa = "CommonModules/МодульА/Ext/Module.bsl";
    let pb = "CommonModules/МодульБ/Ext/Module.bsl";

    let seed = |st: &Storage, a: &[(&str, &str)], b: &[(&str, &str)]| {
        let conn = st.conn();
        let fa = ensure_file(conn, pa);
        let fb = ensure_file(conn, pb);
        set_func(conn, fa, "ПроцА", "() Экспорт");
        set_func(conn, fb, "ПроцБ", "() Экспорт");
        set_calls(conn, fa, a);
        set_calls(conn, fb, b);
    };

    // truth: конечные вызовы, полный пересбор.
    let tmp_t = TempDir::new().unwrap();
    let repo_t = tmp_t.path().join("repo");
    write(&repo_t.join("Configuration.xml"), cfg);
    let mut st_t = fresh_storage(&tmp_t);
    seed(
        &st_t,
        &[("ПроцА", "МодульБ.ПроцБ")],
        &[("ПроцБ", "МодульА.ПроцА")],
    );
    run_index_extras(&repo_t, &mut st_t).unwrap();

    // incr: v1-вызовы → полный пересбор → правка ОБОИХ модулей (v2) → батч-инкремент.
    let tmp_i = TempDir::new().unwrap();
    let repo_i = tmp_i.path().join("repo");
    write(&repo_i.join("Configuration.xml"), cfg);
    let mut st_i = fresh_storage(&tmp_i);
    seed(&st_i, &[("ПроцА", "СтароеИмя")], &[("ПроцБ", "ЕщёСтарое")]);
    run_index_extras(&repo_i, &mut st_i).unwrap();
    // v2: те же вызовы, что в truth.
    {
        let conn = st_i.conn();
        let fa = ensure_file(conn, pa);
        let fb = ensure_file(conn, pb);
        set_calls(conn, fa, &[("ПроцА", "МодульБ.ПроцБ")]);
        set_calls(conn, fb, &[("ПроцБ", "МодульА.ПроцА")]);
    }
    let bsl_a = repo_i
        .join("CommonModules")
        .join("МодульА")
        .join("Ext")
        .join("Module.bsl");
    let bsl_b = repo_i
        .join("CommonModules")
        .join("МодульБ")
        .join("Ext")
        .join("Module.bsl");
    run_incremental_extras(&repo_i, &mut st_i, &[bsl_a, bsl_b], &[]).unwrap();

    assert_eq!(
        snapshot_pcg(st_i.conn()),
        snapshot_pcg(st_t.conn()),
        "proc_call_graph после батч-инкремента 2 файлов != полному пересбору"
    );

    // Явная проверка: обе кросс-ссылки резолвнуты в адреса общих модулей.
    let key = |callee: &str| -> Option<String> {
        st_i.conn()
            .query_row(
                "SELECT callee_proc_key FROM proc_call_graph                      WHERE repo=?1 AND call_type='direct' AND callee_proc_name=?2",
                params![REPO_DEFAULT, callee],
                |r| r.get::<_, Option<String>>(0),
            )
            .unwrap()
    };
    assert_eq!(
        key("МодульБ.ПроцБ"),
        Some(format!("{pb}::ПроцБ")),
        "А→Б резолвнут"
    );
    assert_eq!(
        key("МодульА.ПроцА"),
        Some(format!("{pa}::ПроцА")),
        "Б→А резолвнут"
    );
}

#[test]
fn incremental_direct_shared_edge_survives() {
    // Ключевое свойство per-file при path-привязке ключей: F1 и F2 дают
    // РАЗНЫЕ рёбра — `F1.bsl::A->B` и `F2.bsl::A->B` (caller_proc_key несёт
    // путь файла). F1 дополнительно даёт `F1.bsl::A->C`. Правим F1 → у него
    // остаётся только A->B. Ожидаем: ребро F2 (`F2.bsl::A->B`) не зависит от
    // правки F1 и выживает; `F1.bsl::A->B` остаётся; `F1.bsl::A->C` исчезает.
    // Результат обязан совпасть с полным пересбором.
    fn setup(tmp: &TempDir, f1_edges: &[(&str, &str)]) -> (std::path::PathBuf, Storage, i64) {
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let st = fresh_storage(tmp);
        let f1 = ensure_file(st.conn(), "F1.bsl");
        let f2 = ensure_file(st.conn(), "F2.bsl");
        set_calls(st.conn(), f1, f1_edges);
        set_calls(st.conn(), f2, &[("A", "B")]);
        (repo, st, f1)
    }

    // truth: конечное состояние сразу (F1={A->B}, F2={A->B}), полный пересбор.
    let tmp_t = TempDir::new().unwrap();
    let (repo_t, mut st_t, _) = setup(&tmp_t, &[("A", "B")]);
    run_index_extras(&repo_t, &mut st_t).unwrap();

    // incr: F1 сперва {A->B, A->C}; полный пересбор; затем F1 -> {A->B}; инкремент F1.
    let tmp_i = TempDir::new().unwrap();
    let (repo_i, mut st_i, f1_i) = setup(&tmp_i, &[("A", "B"), ("A", "C")]);
    run_index_extras(&repo_i, &mut st_i).unwrap();
    set_calls(st_i.conn(), f1_i, &[("A", "B")]);
    run_incremental_extras(&repo_i, &mut st_i, &[repo_i.join("F1.bsl")], &[]).unwrap();

    let s_i = snapshot_pcg(st_i.conn());
    assert_eq!(
        s_i,
        snapshot_pcg(st_t.conn()),
        "after incremental != full rebuild (shared edge)"
    );
    assert!(
        s_i.iter().any(|(c, e, _)| c == "F2.bsl::A" && e == "B"),
        "ребро F2 (F2.bsl::A->B) не зависит от правки F1 и выживает"
    );
    assert!(
        s_i.iter().any(|(c, e, _)| c == "F1.bsl::A" && e == "B"),
        "F1.bsl::A->B остаётся (F1 его по-прежнему даёт)"
    );
    assert!(
        !s_i.iter().any(|(_, e, _)| e == "C"),
        "F1.bsl::A->C должно исчезнуть (F1 его больше не даёт)"
    );
}

#[test]
fn backfill_keys_fill_lowercase_cyrillic() {
    use rusqlite::Connection;
    let conn = Connection::open_in_memory().unwrap();
    for ddl in crate::schema::SCHEMA_EXTENSIONS {
        conn.execute_batch(ddl).unwrap();
    }
    // Ребро без ключа (как сразу после INSERT) → backfill заполняет lower().
    conn.execute(
        "INSERT INTO data_links (repo, from_object, from_path, to_object, link_kind) \
         VALUES ('default','A','p','Document.ЗаказКлиента','attr')",
        [],
    )
    .unwrap();
    backfill_data_link_keys(&conn).unwrap();
    let key: String = conn
        .query_row(
            "SELECT to_object_key FROM data_links WHERE to_object='Document.ЗаказКлиента'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(key, "document.заказклиента");

    conn.execute(
        "INSERT INTO role_rights (repo, role_name, object_name, right_name) \
         VALUES ('default','Менеджер','Document.ЗаказКлиента','Read')",
        [],
    )
    .unwrap();
    backfill_role_right_keys(&conn).unwrap();
    let rk: String = conn
        .query_row(
            "SELECT object_name_key FROM role_rights WHERE right_name='Read'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rk, "document.заказклиента");
}

#[test]
fn edt_layer_indexes_nested_subsystems() {
    // Вложенные подсистемы EDT лежат деревом
    // `Subsystems/<Родитель>/Subsystems/<Ребёнок>/<Ребёнок>.mdo`, а обход шёл
    // ровно на два уровня — в реестр попадали только верхнеуровневые (E-2).
    // Вложенность есть только у подсистем: у остальных типов объекты лежат
    // строго на втором уровне, поэтому проверяем обе раскладки сразу.
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");

    let mdo = |name: &str, meta: &str| {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <mdclass:{meta} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\">\n\
             <name>{name}</name>\n\
             <synonym><key>ru</key><value>Синоним {name}</value></synonym>\n\
             </mdclass:{meta}>"
        )
    };

    let subs = src.join("Subsystems");
    write(
        &subs.join("Продажи").join("Продажи.mdo"),
        &mdo("Продажи", "Subsystem"),
    );
    write(
        &subs
            .join("Продажи")
            .join("Subsystems")
            .join("Розница")
            .join("Розница.mdo"),
        &mdo("Розница", "Subsystem"),
    );
    write(
        &subs
            .join("Продажи")
            .join("Subsystems")
            .join("Розница")
            .join("Subsystems")
            .join("Касса")
            .join("Касса.mdo"),
        &mdo("Касса", "Subsystem"),
    );
    write(
        &src.join("Catalogs").join("Товары").join("Товары.mdo"),
        &mdo("Товары", "Catalog"),
    );

    let st = fresh_storage(&tmp);
    run_edt_metadata_layer(tmp.path(), std::slice::from_ref(&src), st.conn()).unwrap();

    let synonym_of = |full_name: &str| -> Option<String> {
        st.conn()
            .query_row(
                "SELECT synonym FROM metadata_objects WHERE full_name = ?1",
                params![full_name],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
    };

    assert_eq!(
        synonym_of("Subsystem.Продажи").as_deref(),
        Some("Синоним Продажи"),
        "верхнеуровневая подсистема как и раньше в реестре"
    );
    assert_eq!(
        synonym_of("Subsystem.Продажи.Subsystem.Розница").as_deref(),
        Some("Синоним Розница"),
        "вложенная подсистема первого уровня обязана попасть в реестр"
    );
    assert_eq!(
        synonym_of("Subsystem.Продажи.Subsystem.Розница.Subsystem.Касса").as_deref(),
        Some("Синоним Касса"),
        "вложенная подсистема второго уровня обязана попасть в реестр"
    );
    assert_eq!(
        synonym_of("Catalog.Товары").as_deref(),
        Some("Синоним Товары"),
        "обычный тип объектов обходом не задет"
    );

    let total: i64 = st
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM metadata_objects WHERE repo = ?",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(total, 4, "три подсистемы дерева и один справочник");
}

#[test]
fn edt_layer_indexes_role_rights() {
    // Права роли в EDT лежат отдельным файлом `Roles/<Имя>/Rights.rights`
    // (у Конфигуратора — `Roles/<Имя>/Ext/Rights.xml`), и фаза для EDT не
    // выполнялась вовсе: таблица оставалась пустой при 649 ролях (E-1).
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    write(
        &src.join("Roles").join("Бухгалтер").join("Rights.rights"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Rights xmlns="http://v8.1c.ru/8.2/roles" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:type="Rights">
    <object>
        <name>Catalog.Контрагенты</name>
        <right><name>Read</name><value>true</value></right>
        <right><name>Update</name><value>false</value></right>
    </object>
    <object>
        <name>Document.ЗаказКлиента</name>
        <right><name>Posting</name><value>true</value></right>
    </object>
</Rights>"#,
    );
    // Каталог роли без файла прав — не должен ронять проход.
    std::fs::create_dir_all(src.join("Roles").join("ПустаяРоль")).unwrap();

    let st = fresh_storage(&tmp);
    run_edt_role_rights(tmp.path(), std::slice::from_ref(&src), st.conn()).unwrap();

    let total: i64 = st
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM role_rights WHERE repo = ?",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(total, 2, "берутся только выданные права, отказ не хранится");

    let role: String = st
        .conn()
        .query_row(
            "SELECT role_name FROM role_rights WHERE object_name='Document.ЗаказКлиента'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(role, "Бухгалтер", "имя роли — каталог-родитель файла прав");

    let key: Option<String> = st
        .conn()
        .query_row(
            "SELECT object_name_key FROM role_rights WHERE object_name='Catalog.Контрагенты'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        key.as_deref(),
        Some("catalog.контрагенты"),
        "ключ поиска достраивается так же, как в формате Конфигуратора"
    );
}

#[test]
fn edt_layer_indexes_modules() {
    // В EDT у объекта нет каталога Ext, модуль формы лежит в
    // `Forms/<Ф>/Module.bsl`, а идентификаторы форм и команд записаны внутри
    // `.mdo` владельца. Фаза перечня модулей для EDT не выполнялась вовсе —
    // таблица оставалась пустой при 18 267 файлах `.bsl` (E-1).
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");

    write(
        &src.join("Catalogs").join("Товары").join("Товары.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="cat-uuid">
  <name>Товары</name>
  <forms uuid="form-uuid">
    <name>ФормаСписка</name>
  </forms>
  <commands uuid="cmd-uuid">
    <name>Печать</name>
  </commands>
</mdclass:Catalog>"#,
    );
    write(
        &src.join("Catalogs").join("Товары").join("ObjectModule.bsl"),
        "Процедура ПередЗаписью(Отказ) КонецПроцедуры",
    );
    write(
        &src.join("Catalogs")
            .join("Товары")
            .join("Forms")
            .join("ФормаСписка")
            .join("Module.bsl"),
        "&НаСервере Процедура ПриСозданииНаСервере(Отказ) КонецПроцедуры",
    );
    write(
        &src.join("Catalogs")
            .join("Товары")
            .join("Commands")
            .join("Печать")
            .join("CommandModule.bsl"),
        "Процедура ОбработкаКоманды(Параметр) КонецПроцедуры",
    );
    write(
        &src.join("CommonModules").join("Общий").join("Общий.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:CommonModule xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="cm-uuid">
  <name>Общий</name>
</mdclass:CommonModule>"#,
    );
    write(
        &src.join("CommonModules").join("Общий").join("Module.bsl"),
        "Процедура Метод() Экспорт КонецПроцедуры",
    );
    // Модуль самой конфигурации владельца-объекта не имеет — как и в формате
    // Конфигуратора, в перечень он попадать не должен.
    write(
        &src.join("Configuration").join("Configuration.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="cfg-uuid">
  <name>Конфигурация</name>
</mdclass:Configuration>"#,
    );
    write(
        &src.join("Configuration").join("SessionModule.bsl"),
        "Процедура УстановкаПараметровСеанса(ТребуемыеПараметры) КонецПроцедуры",
    );

    let st = fresh_storage(&tmp);
    index_metadata_modules_edt(tmp.path(), std::slice::from_ref(&src), st.conn()).unwrap();

    let mut rows: Vec<(String, String, String, Option<String>)> = st
        .conn()
        .prepare(
            "SELECT full_name, module_type, object_id, config_version \
             FROM metadata_modules WHERE repo = ? ORDER BY full_name",
        )
        .unwrap()
        .query_map(params![REPO_DEFAULT], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    rows.sort();

    assert_eq!(
        rows.iter()
            .map(|(f, t, id, _)| (f.as_str(), t.as_str(), id.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (
                "Catalogs.Товары.Command.Печать.CommandModule",
                "CommandModule",
                "cmd-uuid"
            ),
            (
                "Catalogs.Товары.Form.ФормаСписка.FormModule",
                "FormModule",
                "form-uuid"
            ),
            ("Catalogs.Товары.ObjectModule", "ObjectModule", "cat-uuid"),
            ("CommonModules.Общий.Module", "Module", "cm-uuid"),
        ],
        "форма и команда берут идентификатор из .mdo владельца, модуль конфигурации не в перечне"
    );
    assert!(
        rows.iter().all(|(_, _, _, v)| v.is_none()),
        "версии объекта в EDT нет — колонка остаётся пустой, а не выдуманной"
    );

    let code_path: String = st
        .conn()
        .query_row(
            "SELECT code_path FROM metadata_modules WHERE full_name='Catalogs.Товары.ObjectModule'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        code_path, "src/Catalogs/Товары/ObjectModule.bsl",
        "путь модуля — от корня репозитория, через прямые слеши"
    );
}

#[test]
fn command_named_like_its_object_finds_owner() {
    // Подъём к владельцу шёл до папки С ИМЕНЕМ ОБЪЕКТА, поэтому у команды,
    // названной так же, как сам объект, первой снизу оказывалась папка КОМАНДЫ:
    // владелец искался как `Commands/<Имя>.xml` и не находился (E-12).
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");

    // Имя команды совпадает с именем отчёта — самый частый случай.
    let same = repo
        .join("Reports")
        .join("АнализПродаж")
        .join("Commands")
        .join("АнализПродаж")
        .join("Ext")
        .join("CommandModule.bsl");
    write(&same, "Процедура ОбработкаКоманды(П, С) КонецПроцедуры");
    // И команда с собственным именем — проверяем, что прежний случай не сломан.
    let other = repo
        .join("Reports")
        .join("АнализПродаж")
        .join("Commands")
        .join("ПродажиПоКлиентам")
        .join("Ext")
        .join("CommandModule.bsl");
    write(&other, "Процедура ОбработкаКоманды(П, С) КонецПроцедуры");

    write(
        &repo.join("Reports").join("АнализПродаж.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns:xr="x" xmlns:xsi="y">
  <Report uuid="report-uuid">
    <Properties><Name>АнализПродаж</Name></Properties>
    <ChildObjects>
      <Command uuid="cmd-same">
        <Properties><Name>АнализПродаж</Name></Properties>
      </Command>
      <Command uuid="cmd-other">
        <Properties><Name>ПродажиПоКлиентам</Name></Properties>
      </Command>
    </ChildObjects>
  </Report>
</MetaDataObject>"#,
    );

    let (owner_xml, full_name, command_name) = find_object_command_owner(&same)
        .expect("владелец команды, названной как объект, обязан находиться");
    assert_eq!(command_name, "АнализПродаж");
    assert_eq!(full_name, "Reports.АнализПродаж.Command.АнализПродаж");
    assert_eq!(
        owner_xml,
        repo.join("Reports").join("АнализПродаж.xml"),
        "владельцем считается XML объекта, а не несуществующий файл рядом с папкой команды"
    );

    let (_, full_other, _) = find_object_command_owner(&other).expect("прежний случай не сломан");
    assert_eq!(full_other, "Reports.АнализПродаж.Command.ПродажиПоКлиентам");
}

#[test]
fn form_named_form_is_not_doubled_and_finds_owner() {
    // Форма с именем `Form` — обычное имя в английских конфигурациях. Файл её
    // метаданных `Forms/Form.xml` совпадает по имени с описанием формы
    // `Forms/Form/Ext/Form.xml` и попадал в формы как фантом `Form.xml`, а подъём
    // от модуля `Forms/Form/Ext/Form/Module.bsl` до папки с именем формы
    // останавливался на служебной `Ext/Form`, и модуль формы терял владельца.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let forms = repo
        .join("DataProcessors")
        .join("CashForecast")
        .join("Forms");
    write(
        &forms.join("Form.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns:xr="x" xmlns:xsi="y">
  <Form uuid="form-uuid">
    <Properties><Name>Form</Name><FormType>Managed</FormType></Properties>
  </Form>
</MetaDataObject>"#,
    );
    write(
        &forms.join("Form").join("Ext").join("Form.xml"),
        r#"<?xml version="1.0"?>
<Form><Events>
  <Event name="OnOpen">OnOpen</Event>
</Events></Form>"#,
    );
    let module = forms
        .join("Form")
        .join("Ext")
        .join("Form")
        .join("Module.bsl");
    write(
        &module,
        "&AtClient\nProcedure OnOpen(Cancel)\nEndProcedure\n",
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let names: Vec<String> = storage
        .conn()
        .prepare("SELECT form_name FROM metadata_forms ORDER BY form_name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        names,
        vec!["Form".to_string()],
        "файл метаданных формы не описание формы"
    );

    let (owner_xml, full_name) =
        find_form_owner(&module).expect("владелец модуля формы `Form` обязан находиться");
    assert_eq!(full_name, "DataProcessors.CashForecast.Form.Form");
    assert_eq!(
        owner_xml,
        forms.join("Form.xml"),
        "владелец — файл метаданных формы, а не её описание `Ext/Form.xml`"
    );
}

#[test]
fn common_form_indexed_in_both_dump_formats() {
    // У общей формы нет каталога `Forms` — она сама объект: в формате
    // Конфигуратора `CommonForms/<Имя>/Ext/Form.xml`, в EDT
    // `CommonForms/<Имя>/Form.form`. Под разбор пути «форма внутри объекта»
    // это не подходило, и ни одна общая форма в индекс не попадала (E-3).
    let tmp = TempDir::new().unwrap();

    // ── Формат Конфигуратора ────────────────────────────────────────────
    let repo = tmp.path().join("repo");
    let form_xml = repo
        .join("CommonForms")
        .join("ВыборПериода")
        .join("Ext")
        .join("Form.xml");
    let (owner, form_name) =
        decode_form_path(&repo, &form_xml).expect("общая форма обязана разбираться");
    assert_eq!(owner, "CommonForms.ВыборПериода");
    assert_eq!(form_name, "ВыборПериода");

    // Обычная форма разбирается как раньше.
    let usual = repo
        .join("Documents")
        .join("Реализация")
        .join("Forms")
        .join("ФормаДокумента")
        .join("Ext")
        .join("Form.xml");
    assert_eq!(
        decode_form_path(&repo, &usual),
        Some((
            "Documents.Реализация".to_string(),
            "ФормаДокумента".to_string()
        ))
    );

    // ── Формат EDT ──────────────────────────────────────────────────────
    let src = tmp.path().join("src");
    edt_stand(tmp.path());
    write(
        &src.join("CommonForms")
            .join("ВыборПериода")
            .join("ВыборПериода.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:CommonForm xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="cf-uuid">
  <name>ВыборПериода</name>
</mdclass:CommonForm>"#,
    );
    write(
        &src.join("CommonForms")
            .join("ВыборПериода")
            .join("Form.form"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<form:Form xmlns:form="http://g5.1c.ru/v8/dt/form">
  <handlers>
    <event>OnCreateAtServer</event>
    <name>ПриСозданииНаСервере</name>
  </handlers>
</form:Form>"#,
    );

    let st = fresh_storage(&tmp);
    edt_forms::index(&RepoScan::build(tmp.path()), &src, st.conn()).unwrap();

    let (form_name, handlers): (String, String) = st
        .conn()
        .query_row(
            "SELECT form_name, handlers_json FROM metadata_forms \
             WHERE owner_full_name = 'CommonForms.ВыборПериода'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("общая форма EDT обязана попасть в перечень форм");
    assert_eq!(form_name, "ВыборПериода");
    assert!(
        handlers.contains("ПриСозданииНаСервере"),
        "обработчики общей формы читаются: {handlers}"
    );
}

/// Минимальный стенд выгрузки 1C:EDT: признак формата + один справочник.
#[cfg(test)]
fn edt_stand(root: &Path) {
    write(
        &root
            .join("src")
            .join("Configuration")
            .join("Configuration.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="cfg">
  <name>Конфигурация</name>
</mdclass:Configuration>"#,
    );
    write(
        &root
            .join("src")
            .join("Catalogs")
            .join("Товары")
            .join("Товары.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="cat">
  <name>Товары</name>
  <synonym><key>ru</key><value>Товары</value></synonym>
</mdclass:Catalog>"#,
    );
    write(
        &root
            .join("src")
            .join("Catalogs")
            .join("Товары")
            .join("ObjectModule.bsl"),
        "Процедура ПередЗаписью(Отказ) КонецПроцедуры",
    );
}

/// Стенд выгрузки 1C:EDT с объектом-владельцем макетов: отчёт с двумя
/// макетами — схемой компоновки (`.dcs`, вид указан) и печатной формой
/// (`.mxlx`, вид по умолчанию EDT не пишет).
#[cfg(test)]
fn edt_stand_with_report(root: &Path) {
    edt_stand(root);
    write(
        &root
            .join("src")
            .join("Reports")
            .join("Отчет")
            .join("Отчет.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Report xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="rep">
  <name>Отчет</name>
  <synonym><key>ru</key><value>Отчет</value></synonym>
  <templates uuid="t1">
    <name>Схема</name>
    <synonym><key>ru</key><value>Схема компоновки</value></synonym>
    <templateType>DataCompositionSchema</templateType>
  </templates>
  <templates uuid="t2">
    <name>Печать</name>
    <synonym><key>ru</key><value>Печатная форма</value></synonym>
  </templates>
</mdclass:Report>"#,
    );
    write(
        &root
            .join("src")
            .join("Reports")
            .join("Отчет")
            .join("Templates")
            .join("Схема")
            .join("Template.dcs"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<DataCompositionSchema xmlns="http://v8.1c.ru/8.1/data-composition-system/schema">
  <dataSources><name>ИсточникДанных1</name></dataSources>
</DataCompositionSchema>"#,
    );
    write(
        &root
            .join("src")
            .join("Reports")
            .join("Отчет")
            .join("Templates")
            .join("Печать")
            .join("Template.mxlx"),
        "mxlx-байты",
    );
}

/// Схема компоновки с одним набором данных и одним запросом: минимальная, но
/// со всеми секциями, которые нужны проверкам СКД.
const DCS_WITH_QUERY: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<DataCompositionSchema xmlns="http://v8.1c.ru/8.1/data-composition-system/schema"
    xmlns:v8="http://v8.1c.ru/8.1/data/core"
    xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <dataSets>
    <name>НаборДанных1</name>
    <field xsi:type="DataSetFieldField">
      <dataPath>Контрагент</dataPath>
      <title xsi:type="v8:LocalStringType">
        <v8:item><v8:lang>ru</v8:lang><v8:content>Контрагент</v8:content></v8:item>
      </title>
    </field>
    <query>ВЫБРАТЬ Контрагент ИЗ Справочник.Контрагенты</query>
  </dataSets>
  <parameters>
    <name>НачалоПериода</name>
  </parameters>
  <settingsVariants>
    <dcsset:name xmlns:dcsset="http://v8.1c.ru/8.1/data-composition-system/settings">Основной</dcsset:name>
  </settingsVariants>
</DataCompositionSchema>"#;

/// Полный проход формата Конфигуратора: макет-схема попадает в `dcs_schemas` /
/// `dcs_datasets`, а текст запроса даёт ребро `dcs_query` на прочитанный объект.
#[test]
fn dcs_schema_indexed_in_configurator_format() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects><Report>Отчет</Report></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("Reports").join("Отчет.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Report><Properties><Name>Отчет</Name></Properties></Report></MetaDataObject>"#,
    );
    write(
        &repo
            .join("Reports")
            .join("Отчет")
            .join("Templates")
            .join("Схема.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Template><Properties><Name>Схема</Name><TemplateType>DataCompositionSchema</TemplateType></Properties></Template></MetaDataObject>"#,
    );
    write(
        &repo
            .join("Reports")
            .join("Отчет")
            .join("Templates")
            .join("Схема")
            .join("Ext")
            .join("Template.xml"),
        DCS_WITH_QUERY,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    // Повторный полный проход не плодит дублей (проверяется ниже).
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();

    // Состояние рабочего индекса после старого сбоя: наборы записаны,
    // но родительской строки схемы нет.
    conn.execute(
        "DELETE FROM dcs_schemas WHERE template_full_name = 'Report.Отчет.Template.Схема'",
        [],
    )
    .unwrap();
    repair_partial_dcs_schemas(&repo, conn).unwrap();

    let (owner, dss): (String, i64) = conn
        .query_row(
            "SELECT owner_full_name, data_sets_count FROM dcs_schemas \
             WHERE repo = ?1 AND template_full_name = 'Report.Отчет.Template.Схема'",
            params![REPO_DEFAULT],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("схема компоновки обязана попасть в dcs_schemas");
    assert_eq!(owner, "Report.Отчет");
    assert_eq!(dss, 1);

    let (kind, query): (String, String) = conn
        .query_row(
            "SELECT kind, query_text FROM dcs_datasets \
             WHERE repo = ?1 AND data_set_name = 'НаборДанных1'",
            params![REPO_DEFAULT],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("набор данных обязан попасть в dcs_datasets");
    assert_eq!(kind, "query");
    assert!(
        query.contains("Справочник.Контрагенты"),
        "текст запроса сохранён: {query}"
    );

    let to: String = conn
        .query_row(
            "SELECT to_object FROM data_links WHERE repo = ?1 AND link_kind = 'dcs_query'",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .expect("запрос схемы обязан дать ребро dcs_query");
    assert_eq!(to, "Catalog.Контрагенты");
    let key: String = conn
        .query_row(
            "SELECT to_object_key FROM data_links WHERE repo = ?1 AND link_kind = 'dcs_query'",
            params![REPO_DEFAULT],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        key, "catalog.контрагенты",
        "ключ цели заполнен в том же INSERT"
    );

    let count = |sql: &str| -> i64 {
        conn.query_row(sql, params![REPO_DEFAULT], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(count("SELECT COUNT(*) FROM dcs_schemas WHERE repo = ?1"), 1);
    assert_eq!(
        count("SELECT COUNT(*) FROM dcs_datasets WHERE repo = ?1"),
        1
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM data_links WHERE repo = ?1 AND link_kind = 'dcs_query'"),
        1
    );
}

/// Правка `.dcs` наблюдателем меняет `query_text`; удаление файла содержимого
/// убирает и строки, и рёбра.
#[test]
fn dcs_schema_follows_edt_content_edit() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand_with_report(&repo);

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let count =
        |st: &Storage, sql: &str| -> i64 { st.conn().query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(
        count(
            &storage,
            "SELECT COUNT(*) FROM dcs_schemas WHERE template_full_name = 'Report.Отчет.Template.Схема'"
        ),
        1,
        "схема из стенда обязана попасть в таблицу уже полным проходом"
    );

    let dcs = repo
        .join("src")
        .join("Reports")
        .join("Отчет")
        .join("Templates")
        .join("Схема")
        .join("Template.dcs");
    write(&dcs, DCS_WITH_QUERY);
    run_incremental_extras_edt(&repo, &mut storage, std::slice::from_ref(&dcs), &[]).unwrap();

    let query: String = storage
        .conn()
        .query_row(
            "SELECT query_text FROM dcs_datasets \
             WHERE template_full_name = 'Report.Отчет.Template.Схема'",
            [],
            |r| r.get(0),
        )
        .expect("правка .dcs обязана доехать до dcs_datasets");
    assert!(query.contains("Справочник.Контрагенты"));
    assert_eq!(
        count(
            &storage,
            "SELECT COUNT(*) FROM data_links WHERE link_kind = 'dcs_query' AND from_object = 'Report.Отчет'"
        ),
        1
    );

    // Удаление файла содержимого убирает строки схемы и её рёбра.
    std::fs::remove_file(&dcs).unwrap();
    run_incremental_extras_edt(&repo, &mut storage, &[], std::slice::from_ref(&dcs)).unwrap();
    assert_eq!(
        count(
            &storage,
            "SELECT COUNT(*) FROM dcs_schemas WHERE template_full_name = 'Report.Отчет.Template.Схема'"
        ),
        0,
        "нет файла содержимого — нет строки схемы"
    );
    assert_eq!(
        count(&storage, "SELECT COUNT(*) FROM dcs_datasets"),
        0,
        "наборы удалённой схемы тоже уходят"
    );
    assert_eq!(
        count(
            &storage,
            "SELECT COUNT(*) FROM data_links WHERE link_kind = 'dcs_query'"
        ),
        0
    );
}

/// Общий макет-схема: объекта-владельца у него нет, поэтому владельцем записан
/// он сам — и в `dcs_schemas`, и в `from_object` его рёбер.
#[test]
fn dcs_common_template_owns_itself() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand(&repo);
    write(
        &repo
            .join("src")
            .join("CommonTemplates")
            .join("ОбщаяСхема")
            .join("ОбщаяСхема.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:CommonTemplate xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="ct">
  <name>ОбщаяСхема</name>
  <templateType>DataCompositionSchema</templateType>
</mdclass:CommonTemplate>"#,
    );
    write(
        &repo
            .join("src")
            .join("CommonTemplates")
            .join("ОбщаяСхема")
            .join("Template.dcs"),
        DCS_WITH_QUERY,
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let (owner, dss): (String, i64) = storage
        .conn()
        .query_row(
            "SELECT owner_full_name, data_sets_count FROM dcs_schemas \
             WHERE template_full_name = 'CommonTemplate.ОбщаяСхема'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("общий макет-схема обязан попасть в dcs_schemas");
    assert_eq!(owner, "CommonTemplate.ОбщаяСхема");
    assert_eq!(dss, 1);
    let from: String = storage
        .conn()
        .query_row(
            "SELECT from_object FROM data_links \
             WHERE link_kind = 'dcs_query' AND from_object = 'CommonTemplate.ОбщаяСхема'",
            [],
            |r| r.get(0),
        )
        .expect("ребро общего макета обязано иметь владельцем сам макет");
    assert_eq!(from, "CommonTemplate.ОбщаяСхема");
}

#[test]
fn edt_incremental_updates_object_form_and_rights() {
    // До правки инкрементальный путь не срабатывал для EDT ни на одной ветке:
    // разбор путей требовал расширения `xml`, имён `Rights.xml`/`Form.xml` и
    // объекта прямо внутри папки типа. Правка конфигурации не доезжала до
    // индекса до полной переиндексации (E-4).
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand(&repo);

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let synonym = |st: &Storage| -> Option<String> {
        st.conn()
            .query_row(
                "SELECT synonym FROM metadata_objects WHERE full_name = 'Catalog.Товары'",
                [],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
    };
    assert_eq!(
        synonym(&storage).as_deref(),
        Some("Товары"),
        "исходное состояние"
    );

    // ── Правка описания объекта ─────────────────────────────────────────
    let mdo = repo
        .join("src")
        .join("Catalogs")
        .join("Товары")
        .join("Товары.mdo");
    write(
        &mdo,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="cat">
  <name>Товары</name>
  <synonym><key>ru</key><value>Номенклатура</value></synonym>
</mdclass:Catalog>"#,
    );
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&mdo), &[]).unwrap();
    assert_eq!(
        synonym(&storage).as_deref(),
        Some("Номенклатура"),
        "правка описания объекта обязана доехать до индекса"
    );

    // ── Новая форма объекта ─────────────────────────────────────────────
    let form = repo
        .join("src")
        .join("Catalogs")
        .join("Товары")
        .join("Forms")
        .join("ФормаСписка")
        .join("Form.form");
    write(
        &form,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<form:Form xmlns:form="http://g5.1c.ru/v8/dt/form">
  <handlers><event>OnCreateAtServer</event><name>ПриСозданииНаСервере</name></handlers>
</form:Form>"#,
    );
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&form), &[]).unwrap();
    let handlers: String = storage
        .conn()
        .query_row(
            "SELECT handlers_json FROM metadata_forms \
             WHERE owner_full_name = 'Catalogs.Товары' AND form_name = 'ФормаСписка'",
            [],
            |r| r.get(0),
        )
        .expect("новая форма обязана появиться в перечне форм");
    assert!(handlers.contains("ПриСозданииНаСервере"));

    // ── Права роли ──────────────────────────────────────────────────────
    let rights = repo
        .join("src")
        .join("Roles")
        .join("Бухгалтер")
        .join("Rights.rights");
    write(
        &rights,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Rights xmlns="http://v8.1c.ru/8.2/roles" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:type="Rights">
    <object>
        <name>Catalog.Товары</name>
        <right><name>Read</name><value>true</value></right>
    </object>
</Rights>"#,
    );
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&rights), &[]).unwrap();
    let rights_count: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM role_rights WHERE role_name = 'Бухгалтер'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        rights_count, 1,
        "правка прав роли обязана доехать до индекса"
    );
}

#[test]
fn edt_incremental_removes_deleted_object() {
    // Служебной описи выгрузки в EDT нет, поэтому удаление объекта ловится по
    // исчезновению его описания `<Имя>.mdo` (E-4).
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand(&repo);

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let count =
        |st: &Storage, sql: &str| -> i64 { st.conn().query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(
        count(
            &storage,
            "SELECT COUNT(*) FROM metadata_objects WHERE full_name='Catalog.Товары'"
        ),
        1
    );
    assert_eq!(
        count(
            &storage,
            "SELECT COUNT(*) FROM metadata_modules WHERE object_name='Catalogs.Товары'"
        ),
        1,
        "модуль объекта заведён полным проходом"
    );

    let mdo = repo
        .join("src")
        .join("Catalogs")
        .join("Товары")
        .join("Товары.mdo");
    std::fs::remove_file(&mdo).unwrap();
    run_incremental_extras(&repo, &mut storage, &[], std::slice::from_ref(&mdo)).unwrap();

    assert_eq!(
        count(
            &storage,
            "SELECT COUNT(*) FROM metadata_objects WHERE full_name='Catalog.Товары'"
        ),
        0,
        "удалённый объект обязан уйти из реестра"
    );
    assert_eq!(
        count(
            &storage,
            "SELECT COUNT(*) FROM metadata_modules WHERE object_name='Catalogs.Товары'"
        ),
        0,
        "модули удалённого объекта тоже убираются"
    );
}

/// Макеты объектов EDT описаны не отдельным файлом `Templates/<Имя>.xml`, как
/// в выгрузке Конфигуратора, а элементом `<templates>` в `.mdo` владельца:
/// без этой ветки паспортов макетов в перечне не было вовсе.
#[test]
fn edt_layer_indexes_object_templates() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand_with_report(&repo);

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let passport = |st: &Storage, full: &str| -> (String, String, String) {
        st.conn()
            .query_row(
                "SELECT meta_type, name, attributes_json FROM metadata_objects \
                 WHERE repo = ? AND full_name = ?",
                params![REPO_DEFAULT, full],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap_or_else(|e| panic!("паспорт {full} обязан быть в перечне: {e}"))
    };

    let (meta_type, name, json) = passport(&storage, "Report.Отчет.Template.Схема");
    assert_eq!(meta_type, "Template");
    assert_eq!(name, "Схема");
    let p: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(p["owner"].as_str(), Some("Report.Отчет"));
    assert_eq!(p["template_type"].as_str(), Some("DataCompositionSchema"));
    assert!(
        p["content_file"]
            .as_str()
            .unwrap_or_default()
            .ends_with("Template.dcs"),
        "содержимое схемы компоновки лежит в Template.dcs: {p}"
    );
    assert!(
        p["content_size_bytes"].as_u64().unwrap_or(0) > 0,
        "размер файла содержимого должен быть известен: {p}"
    );

    let (_, name, json) = passport(&storage, "Report.Отчет.Template.Печать");
    assert_eq!(name, "Печать");
    let p: serde_json::Value = serde_json::from_str(&json).unwrap();
    // Вид макета EDT по умолчанию не пишет — значит табличный документ.
    assert_eq!(p["template_type"].as_str(), Some("SpreadsheetDocument"));
    assert_eq!(p["content_indexed"].as_bool(), Some(false));
    assert!(
        p["content_note"]
            .as_str()
            .unwrap_or_default()
            .contains("табличный документ"),
        "причина должна называться по факту: {p}"
    );
}

/// Переименование макета в `.mdo` владельца: прежний паспорт уходит, новый
/// заводится, соседние макеты не задеты.
#[test]
fn edt_incremental_templates_follow_mdo() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand_with_report(&repo);

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let count = |st: &Storage, full: &str| -> i64 {
        st.conn()
            .query_row(
                "SELECT COUNT(*) FROM metadata_objects WHERE repo = ? AND full_name = ?",
                params![REPO_DEFAULT, full],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(count(&storage, "Report.Отчет.Template.Схема"), 1);

    let mdo = repo
        .join("src")
        .join("Reports")
        .join("Отчет")
        .join("Отчет.mdo");
    write(
        &mdo,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Report xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="rep">
  <name>Отчет</name>
  <templates uuid="t1">
    <name>Схема2</name>
    <synonym><key>ru</key><value>Схема компоновки</value></synonym>
    <templateType>DataCompositionSchema</templateType>
  </templates>
  <templates uuid="t2">
    <name>Печать</name>
  </templates>
</mdclass:Report>"#,
    );
    run_incremental_extras_edt(&repo, &mut storage, std::slice::from_ref(&mdo), &[]).unwrap();

    assert_eq!(
        count(&storage, "Report.Отчет.Template.Схема"),
        0,
        "прежнее имя макета снято"
    );
    assert_eq!(
        count(&storage, "Report.Отчет.Template.Схема2"),
        1,
        "новое имя макета заведено"
    );
    assert_eq!(
        count(&storage, "Report.Отчет.Template.Печать"),
        1,
        "соседний макет не задет"
    );
}

/// Содержимое макета EDT лежит отдельным файлом: его удаление оставляет
/// паспорт с честной причиной, возврат файла — снова с размером.
#[test]
fn edt_incremental_templates_follow_content_file() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand_with_report(&repo);

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let note_and_size = |st: &Storage| -> (Option<String>, u64) {
        let json: String = st
            .conn()
            .query_row(
                "SELECT attributes_json FROM metadata_objects \
                 WHERE repo = ? AND full_name = 'Report.Отчет.Template.Схема'",
                params![REPO_DEFAULT],
                |r| r.get(0),
            )
            .expect("паспорт макета обязан быть в перечне");
        let p: serde_json::Value = serde_json::from_str(&json).unwrap();
        (
            p["content_note"].as_str().map(|s| s.to_string()),
            p["content_size_bytes"].as_u64().unwrap_or(0),
        )
    };
    assert!(
        note_and_size(&storage).1 > 0,
        "исходно файл содержимого прочитан"
    );

    let dcs = repo
        .join("src")
        .join("Reports")
        .join("Отчет")
        .join("Templates")
        .join("Схема")
        .join("Template.dcs");
    std::fs::remove_file(&dcs).unwrap();
    run_incremental_extras_edt(&repo, &mut storage, &[], std::slice::from_ref(&dcs)).unwrap();
    let (note, size) = note_and_size(&storage);
    assert!(
        note.unwrap_or_default().contains("нет файла содержимого"),
        "у удалённого содержимого причина называется прямо"
    );
    assert_eq!(size, 0, "размера у удалённого файла нет");

    write(
        &dcs,
        r#"<?xml version="1.0" encoding="UTF-8"?><DataCompositionSchema/>"#,
    );
    run_incremental_extras_edt(&repo, &mut storage, std::slice::from_ref(&dcs), &[]).unwrap();
    assert!(
        note_and_size(&storage).1 > 0,
        "вернувшийся файл снова даёт размер"
    );
}

/// У удалённого объекта EDT макеты уходят вместе с ним.
#[test]
fn edt_incremental_removes_templates_of_deleted_object() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand_with_report(&repo);

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let count = |st: &Storage| -> i64 {
        st.conn()
            .query_row(
                "SELECT COUNT(*) FROM metadata_objects WHERE repo = ? AND meta_type = 'Template'",
                params![REPO_DEFAULT],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(count(&storage), 2, "оба макета заведены полным проходом");

    let mdo = repo
        .join("src")
        .join("Reports")
        .join("Отчет")
        .join("Отчет.mdo");
    std::fs::remove_file(&mdo).unwrap();
    run_incremental_extras_edt(&repo, &mut storage, &[], std::slice::from_ref(&mdo)).unwrap();
    assert_eq!(
        count(&storage),
        0,
        "строк Template удалённого объекта остаться не должно"
    );
}

#[test]
fn edt_incremental_bsl_change_resolves_call_edges() {
    // Правка `.bsl` в выгрузке EDT роняла точечное обновление надстройки:
    // резолв рёбер звался с областью пакета (`EdgeScope::Batch`), а временные
    // таблицы области не создавались — «no such table: tmp_pcg_keys». Базовый
    // индекс при этом обновлялся, а граф вызовов и связи данных отставали
    // до перезапуска демона (issue #8).
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand(&repo);

    let callee_rel = "src/CommonModules/МодульА/Module.bsl";
    let caller_rel = "src/CommonModules/МодульБ/Module.bsl";
    write(
        &repo.join(callee_rel.replace('/', std::path::MAIN_SEPARATOR_STR)),
        "Процедура ОбщийМетод() Экспорт КонецПроцедуры",
    );
    write(
        &repo.join(caller_rel.replace('/', std::path::MAIN_SEPARATOR_STR)),
        "Процедура Вызывающая() КонецПроцедуры",
    );

    let mut storage = fresh_storage(&tmp);
    let f_callee = ensure_file(storage.conn(), callee_rel);
    let f_caller = ensure_file(storage.conn(), caller_rel);
    set_func(storage.conn(), f_callee, "ОбщийМетод", "() Экспорт");
    set_func(storage.conn(), f_caller, "Вызывающая", "()");
    run_index_extras(&repo, &mut storage).unwrap();

    // Правка вызывающего модуля: появился вызов экспортной процедуры соседа.
    let caller_path = repo.join(caller_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    write(
        &caller_path,
        "Процедура Вызывающая() МодульА.ОбщийМетод(); КонецПроцедуры",
    );
    set_calls(
        storage.conn(),
        f_caller,
        &[("Вызывающая", "МодульА.ОбщийМетод")],
    );

    run_incremental_extras(&repo, &mut storage, &[caller_path], &[])
        .expect("точечное обновление надстройки на правке .bsl в EDT обязано проходить");

    let key: Option<String> = storage
        .conn()
        .query_row(
            "SELECT callee_proc_key FROM proc_call_graph \
             WHERE call_type='direct' AND caller_proc_key=?1 AND callee_proc_name=?2",
            params![format!("{caller_rel}::Вызывающая"), "МодульА.ОбщийМетод"],
            |r| r.get(0),
        )
        .expect("ребро вызова обязано появиться после точечного обновления");
    assert_eq!(
        key.as_deref(),
        Some(format!("{callee_rel}::ОбщийМетод").as_str()),
        "адрес вызываемой процедуры обязан быть проставлен резолвом по области пакета"
    );
}

#[test]
fn edt_metadata_modules_migrates_old_unique_key() {
    // База, заведённая версией со старым ключом UNIQUE(repo, full_name),
    // мигрировала только в ветке формата Конфигуратора. Для выгрузки EDT
    // миграции не было, и запись модуля падала с «ON CONFLICT clause does not
    // match any PRIMARY KEY or UNIQUE constraint» (issue #8).
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand(&repo);

    let mut storage = fresh_storage(&tmp);
    // Откатываем таблицу к старой схеме — так выглядит база прежних версий.
    storage
        .conn()
        .execute_batch(
            "DROP TABLE metadata_modules; \
             CREATE TABLE metadata_modules ( \
                id INTEGER PRIMARY KEY AUTOINCREMENT, \
                repo TEXT NOT NULL, full_name TEXT NOT NULL, object_name TEXT NOT NULL, \
                module_type TEXT NOT NULL, object_id TEXT NOT NULL, property_id TEXT NOT NULL, \
                config_version TEXT, code_path TEXT, extension_name TEXT, \
                UNIQUE(repo, full_name) );",
        )
        .unwrap();

    run_index_extras(&repo, &mut storage).unwrap();

    let ddl: String = storage
        .conn()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='metadata_modules'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        ddl.contains("extension_name)"),
        "старый ключ обязан быть заменён и в ветке EDT: {ddl}"
    );
    let modules: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM metadata_modules WHERE object_name='Catalogs.Товары'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(modules, 1, "модуль объекта обязан попасть в перечень");
}

#[test]
fn edt_incremental_keeps_exported_procs_registry() {
    // Справочник экспортных процедур в ветке EDT не вёлся пофайлово: процедура,
    // ставшая экспортной в этом же пакете, в справочник не попадала, и вызов к
    // ней оставался без адреса до полного пересбора. В ветке формата
    // Конфигуратора справочник обновляется вместе с модулем.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand(&repo);

    let callee_rel = "src/CommonModules/МодульА/Module.bsl";
    let caller_rel = "src/CommonModules/МодульБ/Module.bsl";
    let callee_path = repo.join(callee_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    let caller_path = repo.join(caller_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    write(&callee_path, "Процедура Старая() Экспорт КонецПроцедуры");
    write(&caller_path, "Процедура Вызывающая() КонецПроцедуры");

    let mut storage = fresh_storage(&tmp);
    let f_callee = ensure_file(storage.conn(), callee_rel);
    let f_caller = ensure_file(storage.conn(), caller_rel);
    set_func(storage.conn(), f_callee, "Старая", "() Экспорт");
    set_func(storage.conn(), f_caller, "Вызывающая", "()");
    run_index_extras(&repo, &mut storage).unwrap();

    // Пакет правок: в модуле-адресате появилась новая экспортная процедура,
    // в вызывающем — вызов к ней.
    write(
        &callee_path,
        "Процедура Старая() Экспорт КонецПроцедуры\nПроцедура Новая() Экспорт КонецПроцедуры",
    );
    set_func(storage.conn(), f_callee, "Новая", "() Экспорт");
    write(
        &caller_path,
        "Процедура Вызывающая() МодульА.Новая(); КонецПроцедуры",
    );
    set_calls(storage.conn(), f_caller, &[("Вызывающая", "МодульА.Новая")]);

    run_incremental_extras(
        &repo,
        &mut storage,
        &[callee_path.clone(), caller_path.clone()],
        &[],
    )
    .unwrap();

    let registered: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM exported_procs WHERE path = ?1 AND name = ?2",
            params![callee_rel, "Новая"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        registered, 1,
        "новая экспортная процедура обязана попасть в справочник"
    );

    let key: Option<String> = storage
        .conn()
        .query_row(
            "SELECT callee_proc_key FROM proc_call_graph \
             WHERE call_type='direct' AND caller_proc_key=?1 AND callee_proc_name=?2",
            params![format!("{caller_rel}::Вызывающая"), "МодульА.Новая"],
            |r| r.get(0),
        )
        .expect("ребро вызова обязано появиться после точечного обновления");
    assert_eq!(
        key.as_deref(),
        Some(format!("{callee_rel}::Новая").as_str()),
        "адрес обязан проставиться по справочнику, обновлённому в том же пакете"
    );

    // Удаление модуля убирает его процедуры из справочника.
    std::fs::remove_file(&callee_path).unwrap();
    storage
        .conn()
        .execute("DELETE FROM functions WHERE file_id = ?", params![f_callee])
        .unwrap();
    run_incremental_extras(&repo, &mut storage, &[], &[callee_path]).unwrap();
    let left: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM exported_procs WHERE path = ?1",
            params![callee_rel],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        left, 0,
        "процедуры удалённого модуля обязаны уйти из справочника"
    );
}

#[test]
fn edt_incremental_migrates_old_unique_key() {
    // Перенос ключа metadata_modules делали только полные проходы. На базе
    // прежней версии точечное обновление продолжало отвечать «ON CONFLICT clause
    // does not match any PRIMARY KEY or UNIQUE constraint» и строку модуля не
    // записывало — а до полного прохода дело могло не дойти вовсе.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand(&repo);

    let mut storage = fresh_storage(&tmp);
    // Откатываем таблицу к старой схеме — так выглядит база прежних версий.
    storage
        .conn()
        .execute_batch(
            "DROP TABLE metadata_modules; \
             CREATE TABLE metadata_modules ( \
                id INTEGER PRIMARY KEY AUTOINCREMENT, \
                repo TEXT NOT NULL, full_name TEXT NOT NULL, object_name TEXT NOT NULL, \
                module_type TEXT NOT NULL, object_id TEXT NOT NULL, property_id TEXT NOT NULL, \
                config_version TEXT, code_path TEXT, extension_name TEXT, \
                UNIQUE(repo, full_name) );",
        )
        .unwrap();

    let module_rel = "src/Catalogs/Товары/ObjectModule.bsl";
    let module_path = repo.join(module_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    write(
        &module_path,
        "Процедура ПередЗаписью(Отказ) Экспорт КонецПроцедуры",
    );
    let f = ensure_file(storage.conn(), module_rel);
    set_func(storage.conn(), f, "ПередЗаписью", "(Отказ) Экспорт");

    run_incremental_extras(&repo, &mut storage, &[module_path], &[]).unwrap();

    let ddl: String = storage
        .conn()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='metadata_modules'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        ddl.contains("extension_name)"),
        "точечный путь обязан перенести старый ключ: {ddl}"
    );
    let modules: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM metadata_modules WHERE code_path = ?1",
            params![module_rel],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        modules, 1,
        "строка модуля обязана записаться после переноса ключа"
    );
}

// ── Вызовы с квалификатором и привязка вызовов из формы ────────────────

/// Пути, общие для тестов этого блока.
const TEST_OBJ: &str = "DataProcessors/Обр/Ext/ObjectModule.bsl";
const TEST_FORM: &str = "DataProcessors/Обр/Forms/Форма/Ext/Form/Module.bsl";
const TEST_CM: &str = "CommonModules/Общий/Ext/Module.bsl";
const TEST_MGR: &str = "Catalogs/Товары/Ext/ManagerModule.bsl";
const TEST_OTHER: &str = "CommonModules/Другой/Ext/Module.bsl";

#[test]
fn callee_key_index_is_partial() {
    // Индекс по адресу цели не должен содержать рёбер с пустым адресом: иначе
    // планировщик берёт его для `callee_proc_key IS NULL` точечного обновления.
    // Проверяем оба места, где индекс создаётся: расширение схемы и пересбор графа.
    let sql = |st: &Storage| -> String {
        st.conn()
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'idx_pcg_callee_key'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    assert!(
        sql(&st).contains("WHERE callee_proc_key IS NOT NULL"),
        "схема"
    );
    run_index_extras(&repo, &mut st).unwrap();
    assert!(
        sql(&st).contains("WHERE callee_proc_key IS NOT NULL"),
        "пересбор графа"
    );
}

#[test]
fn layer_delete_uses_partial_call_type_index() {
    // DELETE слоя графа обязан нести условие `call_type <> 'direct'` буквально:
    // без него SQLite не берёт частичный idx_pcg_call_type_nd и просматривает
    // все рёбра графа (614 тыс. на типовой конфигурации).
    let tmp = TempDir::new().unwrap();
    let st = fresh_storage(&tmp);
    let conn = st.conn();
    conn.execute(
        "INSERT OR IGNORE INTO proc_call_graph \
         (repo, caller_proc_key, callee_proc_name, call_type) \
         VALUES (?1, 'a::b', 'c', 'extension_override')",
        params![REPO_DEFAULT],
    )
    .unwrap();

    let mut stmt = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {DELETE_CALL_LAYER_SQL}"))
        .unwrap();
    let plan: Vec<String> = stmt
        .query_map(params![REPO_DEFAULT, "extension_override"], |r| {
            r.get("detail")
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        plan.iter().any(|d| d.contains("idx_pcg_call_type_nd")),
        "DELETE слоя не берёт частичный индекс типа ребра: {plan:?}"
    );
}

#[test]
fn extension_override_insert_uses_partial_functions_index() {
    // Выборка слоя extension_override идёт по частичному idx_functions_override:
    // без него на каждой правке модуля просматриваются все функции конфигурации
    // (261 тыс.; замер: 1,9 с на холодной базе). Индекс заводит миграция схемы
    // расширений при каждом открытии боевой БД (`migrate_schema` идёт перед
    // `apply_schema_extensions`), поэтому здесь её и вызываем.
    let tmp = TempDir::new().unwrap();
    let st = fresh_storage(&tmp);
    crate::schema::migrate_extensions(st.conn()).unwrap();
    let mut stmt = st
        .conn()
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {EXTENSION_OVERRIDE_INSERT_SQL}"
        ))
        .unwrap();
    let plan: Vec<String> = stmt
        .query_map(params![REPO_DEFAULT], |r| r.get("detail"))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        plan.iter().any(|d| d.contains("idx_functions_override")),
        "вставка слоя не берёт частичный индекс функций: {plan:?}"
    );
}

#[test]
fn batch_resolve_matches_full_resolve() {
    // Резолв пачки не строит карты по всему справочнику экспортных процедур:
    // адреса берутся прямыми запросами по idx_ep_name/idx_ep_owner. Проверяем,
    // что на одинаковых данных результат совпадает с резолвом всего графа,
    // включая честный NULL у неоднозначного имени и у несуществующего метода.
    let p1 = "Documents/Реализация/Ext/ObjectModule.bsl";
    let util = "CommonModules/Util/Ext/Module.bsl";
    let mod_a = "CommonModules/A/Ext/Module.bsl";
    let mod_b = "CommonModules/B/Ext/Module.bsl";
    let cm = "CommonModules/Модуль/Ext/Module.bsl";
    let caller_key = format!("{p1}::ОбработкаПроведения");
    // Локальный вызов, уникальный экспорт, экспорт в двух модулях (NULL),
    // квалифицированный общий модуль, несуществующий метод (NULL).
    let callees: &[&str] = &[
        "МестныйПомощник",
        "ОбщийУникальный",
        "Дубликат",
        "Модуль.Метод",
        "Модуль.НетТакого",
    ];

    // Одинаковые данные в обеих базах: файлы, процедуры, справочник и рёбра
    // графа с NULL-адресом — как их кладёт пофайловая часть пачки.
    let seed = |conn: &rusqlite::Connection| {
        let f1 = ensure_file(conn, p1);
        let fu = ensure_file(conn, util);
        let fa = ensure_file(conn, mod_a);
        let fb = ensure_file(conn, mod_b);
        let fc = ensure_file(conn, cm);
        set_func(conn, f1, "ОбработкаПроведения", "()");
        set_func(conn, f1, "МестныйПомощник", "()");
        set_func(conn, fu, "ОбщийУникальный", "() Экспорт");
        set_func(conn, fa, "Дубликат", "() Экспорт");
        set_func(conn, fb, "Дубликат", "() Экспорт");
        set_func(conn, fc, "Метод", "() Экспорт");
        rebuild_exported_procs(conn).unwrap();
        for callee in callees {
            conn.execute(
                "INSERT OR IGNORE INTO proc_call_graph \
                 (repo, caller_proc_key, callee_proc_name, call_type) \
                 VALUES (?1, ?2, ?3, 'direct')",
                params![REPO_DEFAULT, &caller_key, callee],
            )
            .unwrap();
            conn.execute(
                "INSERT OR IGNORE INTO direct_edge_files (repo, caller, callee, source_file) \
                 VALUES (?1, 'ОбработкаПроведения', ?2, ?3)",
                params![REPO_DEFAULT, callee, p1],
            )
            .unwrap();
        }
    };

    // truth — резолв всего графа.
    let tmp_all = TempDir::new().unwrap();
    let st_all = fresh_storage(&tmp_all);
    seed(st_all.conn());
    edge_rules::resolve_exact_in_graph(st_all.conn(), EdgeScope::All).unwrap();

    // batch — резолв только рёбер файла вызывателя (как в точечном обновлении).
    let tmp_b = TempDir::new().unwrap();
    let st_b = fresh_storage(&tmp_b);
    seed(st_b.conn());
    create_batch_scope(st_b.conn(), &[p1.to_string()]).unwrap();
    edge_rules::resolve_exact_in_graph(st_b.conn(), EdgeScope::Batch).unwrap();

    let keys = |st: &Storage| -> Vec<(String, String, Option<String>)> {
        st.conn()
            .prepare(
                "SELECT caller_proc_key, callee_proc_name, callee_proc_key \
                 FROM proc_call_graph WHERE repo = ?1 ORDER BY callee_proc_name",
            )
            .unwrap()
            .query_map(params![REPO_DEFAULT], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(
        keys(&st_b),
        keys(&st_all),
        "адреса рёбер после резолва пачки != резолву всего графа"
    );

    // Ожидаемые адреса — через bound_to.
    assert_eq!(
        bound_to(
            st_b.conn(),
            &caller_key,
            "МестныйПомощник",
            &format!("{p1}::МестныйПомощник")
        ),
        1,
        "локальный вызов адресуется в свой файл"
    );
    assert_eq!(
        bound_to(
            st_b.conn(),
            &caller_key,
            "ОбщийУникальный",
            &format!("{util}::ОбщийУникальный")
        ),
        1,
        "уникальный экспорт адресуется в единственный модуль"
    );
    assert_eq!(
        bound_to(
            st_b.conn(),
            &caller_key,
            "Модуль.Метод",
            &format!("{cm}::Метод")
        ),
        1,
        "квалифицированный вызов адресуется в общий модуль"
    );
    // Неоднозначное имя и несуществующий метод адреса не получают.
    let key = |callee: &str| -> Option<String> {
        st_b.conn()
            .query_row(
                "SELECT callee_proc_key FROM proc_call_graph \
                 WHERE repo = ?1 AND call_type = 'direct' \
                   AND caller_proc_key = ?2 AND callee_proc_name = ?3",
                params![REPO_DEFAULT, &caller_key, callee],
                |r| r.get::<_, Option<String>>(0),
            )
            .unwrap()
    };
    assert_eq!(
        key("Дубликат"),
        None,
        "имя экспортно в двух модулях — адрес не выводится"
    );
    assert_eq!(
        key("Модуль.НетТакого"),
        None,
        "метода в модуле нет — адрес не выводится"
    );
}

#[test]
fn form_owner_candidates_layouts() {
    // Конфигуратор.
    assert_eq!(
        form_owner_object_module_candidates(TEST_FORM),
        vec![TEST_OBJ.to_string()]
    );
    // 1C:EDT — между `/Forms/<Форма>/` и `Module.bsl` ничего нет.
    assert_eq!(
        form_owner_object_module_candidates("src/DataProcessors/Обр/Forms/Форма/Module.bsl"),
        vec!["src/DataProcessors/Обр/ObjectModule.bsl".to_string()]
    );
    // Внешняя обработка/отчёт — два кандидата, модуль объекта уточняется по
    // справочнику уже в правиле.
    assert_eq!(
        form_owner_object_module_candidates("external/Обр/Form/Форма/Form.obj.bsl"),
        vec![
            "external/Обр/ExternalDataProcessor.obj.bsl".to_string(),
            "external/Обр/ExternalReport.obj.bsl".to_string(),
        ]
    );
    // Не модуль формы объекта — кандидатов нет.
    assert!(form_owner_object_module_candidates("CommonForms/Ф/Ext/Form/Module.bsl").is_empty());
    assert!(form_owner_object_module_candidates(TEST_OBJ).is_empty());
    assert!(form_owner_object_module_candidates(TEST_CM).is_empty());
}

#[test]
fn form_call_resolves_to_own_object_module() {
    // Полный пересбор: вызов `ОбработкаОбъект.Метод` из модуля формы обязан
    // привязаться к модулю объекта этой формы, а неэкспортное имя и
    // платформенный метод — отсеяться.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    {
        let conn = st.conn();
        let obj = ensure_file(conn, TEST_OBJ);
        let form = ensure_file(conn, TEST_FORM);
        let cm = ensure_file(conn, TEST_CM);
        set_func(conn, obj, "Метод", "() Экспорт");
        set_func(conn, obj, "Локальный", "()");
        set_func(conn, cm, "Метод", "() Экспорт");
        set_calls(
            conn,
            form,
            &[
                ("ПриСоздании", "ОбработкаОбъект.Метод"),
                ("ПриСоздании", "ОбработкаОбъект.Локальный"),
                ("ПриСоздании", "Запрос.Выполнить"),
                ("ПриСоздании", "Общий.Метод"),
            ],
        );
    }
    run_index_extras(&repo, &mut st).unwrap();

    let caller = format!("{TEST_FORM}::ПриСоздании");
    let rows = |callee: &str| -> i64 {
        st.conn()
            .query_row(
                "SELECT COUNT(*) FROM proc_call_graph \
                 WHERE repo = ?1 AND call_type = 'direct' AND caller_proc_key = ?2 \
                   AND callee_proc_name = ?3",
                params![REPO_DEFAULT, &caller, callee],
                |r| r.get(0),
            )
            .unwrap()
    };
    let key = |callee: &str| -> Option<String> {
        st.conn()
            .query_row(
                "SELECT callee_proc_key FROM proc_call_graph \
                 WHERE repo = ?1 AND call_type = 'direct' AND caller_proc_key = ?2 \
                   AND callee_proc_name = ?3",
                params![REPO_DEFAULT, &caller, callee],
                |r| r.get::<_, Option<String>>(0),
            )
            .unwrap()
    };

    assert_eq!(rows("ОбработкаОбъект.Метод"), 1, "вызов из формы привязан");
    assert_eq!(
        key("ОбработкаОбъект.Метод"),
        Some(format!("{TEST_OBJ}::Метод")),
        "вызов из формы ведёт в модуль объекта этой формы"
    );
    assert_eq!(rows("Общий.Метод"), 1);
    assert_eq!(
        key("Общий.Метод"),
        Some(format!("{TEST_CM}::Метод")),
        "правило общего модуля (в), не модуль объекта"
    );
    assert_eq!(
        rows("ОбработкаОбъект.Локальный"),
        0,
        "неэкспортный метод модуля объекта отсеян"
    );
    assert_eq!(rows("Запрос.Выполнить"), 0, "платформенный метод отсеян");
}

#[test]
fn bound_callees_form_to_object_module() {
    // Тот же вызов из формы, что и в form_call_resolves_to_own_object_module:
    // адрес определения берём не перебором имён, а прямо из графа — сразу все
    // вызовы процедуры одним запросом.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    {
        let conn = st.conn();
        let obj = ensure_file(conn, TEST_OBJ);
        let form = ensure_file(conn, TEST_FORM);
        set_func(conn, obj, "Метод", "() Экспорт");
        set_calls(conn, form, &[("ПриСоздании", "ОбработкаОбъект.Метод")]);
    }
    run_index_extras(&repo, &mut st).unwrap();

    let bound = crate::qualified_callers::bound_callees(&st, TEST_FORM, "ПриСоздании");
    assert_eq!(
        bound.at("ОбработкаОбъект.Метод", 1),
        [("Метод".to_string(), TEST_OBJ.to_string())],
        "вызов из формы ведёт в модуль объекта этой формы"
    );
    assert!(
        bound.at("ОбработкаОбъект.НетТакого", 1).is_empty(),
        "вызова нет в графе — привязки нет"
    );
    assert!(
        crate::qualified_callers::bound_callees(&st, TEST_FORM, "НетТакойПроцедуры")
            .at("ОбработкаОбъект.Метод", 1)
            .is_empty(),
        "у процедуры без вызовов привязок нет"
    );
}

/// `ЭтотОбъект.Метод` и `ЭтаФорма.Метод` ведут в модуль вызывателя, а не в модуль
/// объекта формы; точечное обновление даёт тот же граф (#250).
#[test]
fn own_module_receiver_resolves_to_caller_module() {
    const ORDINARY: &str = "DataProcessors/Обр/Forms/Обычная/Ext/Form.bin";
    let form_calls: &[(&str, &str)] = &[
        ("П", "ЭтотОбъект.Метод"),
        ("П", "этаформа.МЕТОД"),
        ("П", "ThisForm.Метод"),
        ("П", "ЭтотОбъект.Локальный"),
        ("П", "ЭтотОбъект.ТолькоВОбъекте"),
        ("П", "ЭтотОбъект.Закрыть"),
    ];
    let seed = |conn: &rusqlite::Connection, calls: &[(&str, &str)]| {
        let [obj, form, cm, ordinary] =
            [TEST_OBJ, TEST_FORM, TEST_CM, ORDINARY].map(|path| ensure_file(conn, path));
        for file in [obj, form, cm, ordinary] {
            set_func(conn, file, "Метод", "() Экспорт");
        }
        set_func(conn, form, "Локальный", "()");
        set_func(conn, obj, "ТолькоВОбъекте", "() Экспорт");
        set_calls(conn, form, calls);
        set_calls(conn, obj, &[("П", "ThisObject.Метод")]);
        set_calls(
            conn,
            cm,
            &[("П", "ЭтотОбъект.Метод"), ("П", "ЭтаФорма.Метод")],
        );
        set_calls(conn, ordinary, &[("П", "ЭтотОбъект.Метод")]);
        form
    };
    let storage = |calls: &[(&str, &str)]| {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let mut st = fresh_storage(&tmp);
        let form = seed(st.conn(), calls);
        run_index_extras(&repo, &mut st).unwrap();
        (tmp, repo, st, form)
    };
    let (_full_dir, _, full, _) = storage(form_calls);
    let bound = |path: &str, callee: &str| {
        crate::qualified_callers::bound_callees(&full, path, "П")
            .at(callee, 1)
            .pop()
            .map(|(name, file)| format!("{file}::{name}"))
    };
    let own = |path: &str| Some(format!("{path}::Метод"));

    assert_eq!(bound(TEST_FORM, "ЭтотОбъект.Метод"), own(TEST_FORM));
    assert_eq!(bound(TEST_FORM, "этаформа.МЕТОД"), own(TEST_FORM));
    assert_eq!(bound(TEST_FORM, "ThisForm.Метод"), own(TEST_FORM));
    assert_eq!(bound(TEST_OBJ, "ThisObject.Метод"), own(TEST_OBJ));
    assert_eq!(bound(TEST_CM, "ЭтотОбъект.Метод"), own(TEST_CM));
    // `ЭтаФорма` вне формы — чужая форма в параметре.
    assert_eq!(bound(TEST_CM, "ЭтаФорма.Метод"), None);
    // Неэкспортная процедура и платформенный метод через точку недоступны.
    assert_eq!(bound(TEST_FORM, "ЭтотОбъект.Локальный"), None);
    assert_eq!(bound(TEST_FORM, "ЭтотОбъект.Закрыть"), None);
    // `ЭтотОбъект` управляемой формы — сама форма: метода объекта у неё нет.
    // В обычной форме это объект, и решает правило (д).
    assert_eq!(bound(TEST_FORM, "ЭтотОбъект.ТолькоВОбъекте"), None);
    assert_eq!(bound(ORDINARY, "ЭтотОбъект.Метод"), own(TEST_OBJ));

    let callers = crate::qualified_callers::callers_of_definition(&full, "Метод", TEST_CM);
    assert_eq!(callers.len(), 1, "{callers:?}");

    let (_part_dir, repo, mut part, form) = storage(&[("П", "ЭтотОбъект.Старый")]);
    set_calls(part.conn(), form, form_calls);
    run_incremental_extras(&repo, &mut part, &[repo.join(TEST_FORM)], &[]).unwrap();
    assert_eq!(snapshot_pcg(part.conn()), snapshot_pcg(full.conn()));
}

#[test]
fn form_call_incremental_matches_full_rebuild() {
    let truth_edges: &[(&str, &str)] = &[
        ("ПриСоздании", "ОбработкаОбъект.Метод"),
        ("ПриСоздании", "ОбработкаОбъект.Локальный"),
        ("ПриСоздании", "Запрос.Выполнить"),
        ("ПриСоздании", "Общий.Метод"),
    ];
    // Начальное состояние репо (модули и функции) — одинаковое в обоих прогонах.
    let seed = |conn: &rusqlite::Connection, form_edges: &[(&str, &str)]| -> i64 {
        let obj = ensure_file(conn, TEST_OBJ);
        let form = ensure_file(conn, TEST_FORM);
        let cm = ensure_file(conn, TEST_CM);
        set_func(conn, obj, "Метод", "() Экспорт");
        set_func(conn, obj, "Локальный", "()");
        set_func(conn, cm, "Метод", "() Экспорт");
        set_calls(conn, form, form_edges);
        form
    };

    // truth: конечное состояние сразу, полный пересбор.
    let tmp_t = TempDir::new().unwrap();
    let repo_t = tmp_t.path().join("repo");
    std::fs::create_dir(&repo_t).unwrap();
    let mut st_t = fresh_storage(&tmp_t);
    seed(st_t.conn(), truth_edges);
    run_index_extras(&repo_t, &mut st_t).unwrap();

    // incr: сперва одно старое ребро, полный пересбор; затем вызовы truth и
    // батч-инкремент только по модулю формы.
    let tmp_i = TempDir::new().unwrap();
    let repo_i = tmp_i.path().join("repo");
    std::fs::create_dir(&repo_i).unwrap();
    let mut st_i = fresh_storage(&tmp_i);
    let form_i = seed(st_i.conn(), &[("ПриСоздании", "ОбработкаОбъект.Старый")]);
    run_index_extras(&repo_i, &mut st_i).unwrap();
    set_calls(st_i.conn(), form_i, truth_edges);
    run_incremental_extras(&repo_i, &mut st_i, &[repo_i.join(TEST_FORM)], &[]).unwrap();

    assert_eq!(
        snapshot_pcg(st_i.conn()),
        snapshot_pcg(st_t.conn()),
        "proc_call_graph после батч-инкремента != полному пересбору (вызов из формы)"
    );

    let key = |conn: &rusqlite::Connection| -> Option<String> {
        conn.query_row(
            "SELECT callee_proc_key FROM proc_call_graph \
             WHERE repo = ?1 AND call_type = 'direct' AND callee_proc_name = ?2",
            params![REPO_DEFAULT, "ОбработкаОбъект.Метод"],
            |r| r.get::<_, Option<String>>(0),
        )
        .unwrap()
    };
    assert_eq!(
        key(st_i.conn()),
        Some(format!("{TEST_OBJ}::Метод")),
        "инкремент дал тот же адрес, что и полный пересбор"
    );
}

#[test]
fn form_call_not_bound_from_client_procedure() {
    // Из процедуры `&НаКлиенте` модуль объекта недоступен — вызов не привязывается.
    // `&НаСервере`, `&НаКлиентеНаСервереБезКонтекста` и процедура без записи в
    // functions привязываются, как раньше. Обе раскладки: Конфигуратор и EDT.
    const EDT_OBJ: &str = "src/DataProcessors/Обр2/ObjectModule.bsl";
    const EDT_FORM: &str = "src/DataProcessors/Обр2/Forms/Форма/Module.bsl";
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    {
        let conn = st.conn();
        for (obj_path, form_path) in [(TEST_OBJ, TEST_FORM), (EDT_OBJ, EDT_FORM)] {
            let obj = ensure_file(conn, obj_path);
            let form = ensure_file(conn, form_path);
            set_func(conn, obj, "Метод", "() Экспорт");
            set_func_doc(conn, form, "Клиент", "()", "procedure &НаКлиенте");
            set_func_doc(conn, form, "Сервер", "()", "procedure &НаСервере");
            set_func_doc(
                conn,
                form,
                "Везде",
                "()",
                "procedure &НаКлиентеНаСервереБезКонтекста",
            );
            set_calls(
                conn,
                form,
                &[
                    ("Клиент", "КонтекстКлиент.Метод"),
                    ("Сервер", "ОбработкаОбъект.Метод"),
                    ("Везде", "ОбъектОтчета.Метод"),
                    ("БезЗаписи", "Объект2.Метод"),
                ],
            );
        }
    }
    run_index_extras(&repo, &mut st).unwrap();

    for (obj_path, form_path) in [(TEST_OBJ, TEST_FORM), (EDT_OBJ, EDT_FORM)] {
        let target = format!("{obj_path}::Метод");
        let b = |proc_name: &str, callee: &str| -> i64 {
            bound_to(
                st.conn(),
                &format!("{form_path}::{proc_name}"),
                callee,
                &target,
            )
        };
        assert_eq!(
            b("Клиент", "КонтекстКлиент.Метод"),
            0,
            "{form_path}: вызов из &НаКлиенте не привязан"
        );
        assert_eq!(
            b("Сервер", "ОбработкаОбъект.Метод"),
            1,
            "{form_path}: &НаСервере привязан"
        );
        assert_eq!(
            b("Везде", "ОбъектОтчета.Метод"),
            1,
            "{form_path}: &НаКлиентеНаСервереБезКонтекста привязан"
        );
        assert_eq!(
            b("БезЗаписи", "Объект2.Метод"),
            1,
            "{form_path}: процедура без записи в functions привязана"
        );
    }
}

#[test]
fn form_call_not_bound_for_common_module_variable() {
    // Переменная `Модуль<Имя>` при существующем общем модуле `<Имя>` — это
    // `ОбщегоНазначения.ОбщийМодуль("<Имя>")`, а не объект: к модулю объекта не
    // привязывается. Общего модуля «Обмена» нет — `МодульОбмена` привязывается.
    const CM_CLIENT: &str = "CommonModules/СообщенияКлиент/Ext/Module.bsl";
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    {
        let conn = st.conn();
        let obj = ensure_file(conn, TEST_OBJ);
        let form = ensure_file(conn, TEST_FORM);
        let cm = ensure_file(conn, CM_CLIENT);
        set_func(conn, obj, "Отправить", "() Экспорт");
        set_func(conn, cm, "Отправить", "() Экспорт");
        set_calls(
            conn,
            form,
            &[
                ("ПриСоздании", "МодульСообщенияКлиент.Отправить"),
                ("ПриСоздании", "МодульОбмена.Отправить"),
            ],
        );
    }
    run_index_extras(&repo, &mut st).unwrap();

    let caller = format!("{TEST_FORM}::ПриСоздании");
    let target = format!("{TEST_OBJ}::Отправить");
    assert_eq!(
        bound_to(
            st.conn(),
            &caller,
            "МодульСообщенияКлиент.Отправить",
            &target
        ),
        0,
        "общий модуль в переменной — не модуль объекта"
    );
    assert_eq!(
        bound_to(st.conn(), &caller, "МодульОбмена.Отправить", &target),
        1,
        "общего модуля «Обмена» нет — привязка остаётся"
    );
}

#[test]
fn form_call_filters_understand_english_variant() {
    // Английский вариант языка: `&AtClient` и `Module<Имя>` — те же исключения,
    // что `&НаКлиенте` и `Модуль<Имя>`. `&AtClientAtServerNoContext` привязывается.
    // `Export` разборщик записывает в `args` как ` Экспорт` — так и в фикстуре.
    const CM_CLIENT: &str = "CommonModules/MessagesClient/Ext/Module.bsl";
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    {
        let conn = st.conn();
        let obj = ensure_file(conn, TEST_OBJ);
        let form = ensure_file(conn, TEST_FORM);
        let cm = ensure_file(conn, CM_CLIENT);
        set_func(conn, obj, "Send", "() Экспорт");
        set_func(conn, cm, "Send", "() Экспорт");
        set_func_doc(conn, form, "OnClient", "()", "procedure &AtClient");
        set_func_doc(
            conn,
            form,
            "Anywhere",
            "()",
            "procedure &AtClientAtServerNoContext",
        );
        set_calls(
            conn,
            form,
            &[
                ("OnClient", "ClientContext.Send"),
                ("Anywhere", "ReportObject.Send"),
                ("OnCreateAtServer", "ModuleMessagesClient.Send"),
                ("OnCreateAtServer", "ModuleExchange.Send"),
            ],
        );
    }
    run_index_extras(&repo, &mut st).unwrap();

    let target = format!("{TEST_OBJ}::Send");
    let b = |proc_name: &str, callee: &str| -> i64 {
        bound_to(
            st.conn(),
            &format!("{TEST_FORM}::{proc_name}"),
            callee,
            &target,
        )
    };
    assert_eq!(
        b("OnClient", "ClientContext.Send"),
        0,
        "вызов из &AtClient не привязан"
    );
    assert_eq!(
        b("Anywhere", "ReportObject.Send"),
        1,
        "&AtClientAtServerNoContext привязан"
    );
    assert_eq!(
        b("OnCreateAtServer", "ModuleMessagesClient.Send"),
        0,
        "общий модуль в переменной Module<Имя> — не модуль объекта"
    );
    assert_eq!(
        b("OnCreateAtServer", "ModuleExchange.Send"),
        1,
        "общего модуля «Exchange» нет — привязка остаётся"
    );
}

#[test]
fn prunes_english_platform_balast_with_the_same_guards() {
    // Английские пары балласта удаляются так же, как русские, и под теми же
    // защитами: экспортное в конфигурации имя (`Find`) не трогается. `Export` разборщик
    // записывает в `args` как ` Экспорт` — так и в фикстуре.
    let tmp = TempDir::new().unwrap();
    let st = fresh_storage(&tmp);
    let conn = st.conn();
    let p1 = "Documents/Sales/Ext/ObjectModule.bsl";
    let util = "CommonModules/Util/Ext/Module.bsl";
    let f1 = ensure_file(conn, p1);
    let fu = ensure_file(conn, util);
    set_func(conn, f1, "Posting", "()");
    set_func(conn, fu, "Find", "() Экспорт");
    set_calls(
        conn,
        f1,
        &[
            ("Posting", "Add"),
            ("Posting", "BeginTransaction"),
            ("Posting", "CallbackDescription"),
            ("Posting", "NotifyDescription"),
            ("Posting", "Find"),
        ],
    );
    build_call_graph(conn).unwrap();
    let exists = |callee: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM proc_call_graph \
             WHERE call_type='direct' AND caller_proc_key=?1 AND callee_proc_name=?2",
            params![format!("{p1}::Posting"), callee],
            |r| r.get(0),
        )
        .unwrap()
    };
    for balast in [
        "Add",
        "BeginTransaction",
        "CallbackDescription",
        "NotifyDescription",
    ] {
        assert_eq!(exists(balast), 0, "{balast}: балласт удаляется");
    }
    assert_eq!(
        exists("Find"),
        1,
        "экспортное в конфигурации имя сохраняется"
    );
}

#[test]
fn form_call_filters_incremental_matches_full_rebuild() {
    // Оба исключения дают после батч-инкремента тот же граф (с адресами), что и
    // полный пересбор.
    const CM_CLIENT: &str = "CommonModules/СообщенияКлиент/Ext/Module.bsl";
    let truth_edges: &[(&str, &str)] = &[
        ("Клиент", "КонтекстКлиент.Метод"),
        ("Сервер", "ОбработкаОбъект.Метод"),
        ("Сервер", "МодульСообщенияКлиент.Метод"),
        ("Сервер", "МодульОбмена.Метод"),
    ];
    let seed = |conn: &rusqlite::Connection, form_edges: &[(&str, &str)]| -> i64 {
        let obj = ensure_file(conn, TEST_OBJ);
        let form = ensure_file(conn, TEST_FORM);
        let cm = ensure_file(conn, CM_CLIENT);
        set_func(conn, obj, "Метод", "() Экспорт");
        set_func(conn, cm, "Метод", "() Экспорт");
        set_func_doc(conn, form, "Клиент", "()", "procedure &НаКлиенте");
        set_func_doc(conn, form, "Сервер", "()", "procedure &НаСервере");
        set_calls(conn, form, form_edges);
        form
    };

    // truth: конечное состояние сразу, полный пересбор.
    let tmp_t = TempDir::new().unwrap();
    let repo_t = tmp_t.path().join("repo");
    std::fs::create_dir(&repo_t).unwrap();
    let mut st_t = fresh_storage(&tmp_t);
    seed(st_t.conn(), truth_edges);
    run_index_extras(&repo_t, &mut st_t).unwrap();

    // incr: сперва одно старое ребро и полный пересбор, затем вызовы truth и
    // батч-инкремент только по модулю формы.
    let tmp_i = TempDir::new().unwrap();
    let repo_i = tmp_i.path().join("repo");
    std::fs::create_dir(&repo_i).unwrap();
    let mut st_i = fresh_storage(&tmp_i);
    let form_i = seed(st_i.conn(), &[("Сервер", "ОбработкаОбъект.Старый")]);
    run_index_extras(&repo_i, &mut st_i).unwrap();
    set_calls(st_i.conn(), form_i, truth_edges);
    run_incremental_extras(&repo_i, &mut st_i, &[repo_i.join(TEST_FORM)], &[]).unwrap();

    assert_eq!(
        snapshot_direct_keys(st_i.conn()),
        snapshot_direct_keys(st_t.conn()),
        "граф с адресами после батч-инкремента != полному пересбору"
    );
    let target = format!("{TEST_OBJ}::Метод");
    let client = format!("{TEST_FORM}::Клиент");
    let server = format!("{TEST_FORM}::Сервер");
    assert_eq!(
        bound_to(st_i.conn(), &client, "КонтекстКлиент.Метод", &target),
        0,
        "клиентская процедура"
    );
    assert_eq!(
        bound_to(st_i.conn(), &server, "МодульСообщенияКлиент.Метод", &target),
        0,
        "общий модуль в переменной"
    );
    assert_eq!(
        bound_to(st_i.conn(), &server, "ОбработкаОбъект.Метод", &target),
        1,
        "объект формы"
    );
    assert_eq!(
        bound_to(st_i.conn(), &server, "МодульОбмена.Метод", &target),
        1,
        "общего модуля «Обмена» нет"
    );
}

#[test]
fn qualified_callers_common_manager_and_form() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    {
        let conn = st.conn();
        let cm = ensure_file(conn, TEST_CM);
        let mgr = ensure_file(conn, TEST_MGR);
        let obj = ensure_file(conn, TEST_OBJ);
        let form = ensure_file(conn, TEST_FORM);
        let other = ensure_file(conn, TEST_OTHER);
        set_func(conn, cm, "Проц", "() Экспорт");
        set_func(conn, mgr, "Проц", "() Экспорт");
        set_func(conn, obj, "Проц", "() Экспорт");
        set_calls(conn, form, &[("ПриСоздании", "ОбработкаОбъект.Проц")]);
        set_calls(
            conn,
            other,
            &[
                ("А", "Общий.Проц"),
                ("Е", "оБщий.Проц"),
                ("Б", "Справочники.Товары.Проц"),
                ("В", "Catalogs.Товары.Проц"),
                ("Г", "Проц"),
                ("Д", "Запрос.Проц"),
            ],
        );
    }
    run_index_extras(&repo, &mut st).unwrap();

    let addressed =
        crate::qualified_callers::resolved_callers(&st, "Проц", &|p| p == TEST_CM).unwrap();
    let mut names: Vec<_> = addressed.iter().map(|call| call.callee.as_str()).collect();
    names.sort();
    assert_eq!(names, ["Общий.Проц", "оБщий.Проц"]);
    assert!(
        crate::qualified_callers::resolved_callers(&st, "Проц", &|_| false)
            .unwrap()
            .is_empty()
    );

    let got = crate::qualified_callers::qualified_callers(&st, "Проц");
    let mut names: Vec<&str> = got.iter().map(|c| c.callee.as_str()).collect();
    names.sort();
    names.dedup();
    assert_eq!(
        names,
        vec![
            "Catalogs.Товары.Проц",
            "ОбработкаОбъект.Проц",
            "Общий.Проц",
            "Справочники.Товары.Проц",
            "оБщий.Проц",
        ],
        "ровно вызовы с квалификатором: без голого имени и платформенного метода"
    );

    let mut ids: Vec<i64> = got.iter().filter_map(|c| c.id).collect();
    ids.sort();
    let total_ids = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), total_ids, "дублей по id нет");

    assert!(crate::qualified_callers::qualified_callers(&st, "").is_empty());
    assert!(crate::qualified_callers::qualified_callers(&st, "Общий.Проц").is_empty());
}

#[test]
fn resume_пропускает_собранные_фазы_и_повторяет_после_изменения() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write_config_level_fixture(&repo);

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    assert!(storage.extras_build_complete(), "слой дошёл до конца");

    let done: u32 = storage
        .conn()
        .query_row(
            "SELECT value FROM index_state WHERE key = 'extras_resume_done'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(done, EXTRAS_PHASE_COUNT, "отмечены все фазы слоя");

    // Имитируем обрыв после фазы прав: сдвигаем отметку назад, чистим таблицу
    // прав. Повторный проход обязан ДОБРАТЬ права с точки возобновления, а не
    // начать с нуля и не пропустить фазу.
    storage
        .conn()
        .execute("DELETE FROM role_rights", [])
        .unwrap();
    storage
        .conn()
        .execute(
            "INSERT OR REPLACE INTO index_state (key, value) VALUES ('extras_resume_done', ?1)",
            params![PH_ROLE_RIGHTS.to_string()],
        )
        .unwrap();
    run_index_extras(&repo, &mut storage).unwrap();
    let rr: i64 = storage
        .conn()
        .query_row("SELECT COUNT(*) FROM role_rights", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rr, 1, "права пересобраны с точки возобновления");

    // Изменение входа сбрасывает прогресс: правим Rights.xml — фаза обязана
    // собраться заново, а не остаться пропущенной по старому отпечатку.
    write(
        &repo
            .join("Roles")
            .join("Роль1")
            .join("Ext")
            .join("Rights.xml"),
        r#"<?xml version="1.0"?>
<Rights xmlns="r"><object>
  <name>Document.РеализацияТоваровУслуг</name>
  <right><name>Read</name><value>true</value></right>
  <right><name>Posting</name><value>true</value></right>
</object></Rights>"#,
    );
    run_index_extras(&repo, &mut storage).unwrap();
    let rights: i64 = storage
        .conn()
        .query_row("SELECT COUNT(*) FROM role_rights", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rights, 2, "изменившийся вход — фаза собрана заново");
}

/// Точечное обновление по новой правке, затем файл вернулся к прежнему виду, а
/// точечного обновления по нему не было (процесс остановили, правка пришла без
/// демона): полный проход обязан пересобрать слой, а не поверить старым отметкам.
#[test]
fn возврат_файла_после_точечного_обновления_пересобирает_слой() {
    let rights = |values: &[&str]| {
        let items: String = values
            .iter()
            .map(|name| format!("<right><name>{name}</name><value>true</value></right>"))
            .collect();
        format!(
            r#"<?xml version="1.0"?>
<Rights xmlns="r"><object><name>Document.РеализацияТоваровУслуг</name>{items}</object></Rights>"#
        )
    };
    let count = |st: &Storage| -> i64 {
        st.conn()
            .query_row("SELECT COUNT(*) FROM role_rights", [], |r| r.get(0))
            .unwrap()
    };
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write_config_level_fixture(&repo);
    let file = repo.join("Roles/Роль1/Ext/Rights.xml");
    // Отпечаток берёт хеш из таблицы файлов; здесь её нет, и вместо него идут
    // размер и время файла. Одинаковое время повторяет возврат содержимого.
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let put = |values: &[&str]| {
        write(&file, &rights(values));
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(time)
            .unwrap();
    };

    let mut storage = fresh_storage(&tmp);
    put(&["Read"]);
    run_index_extras(&repo, &mut storage).unwrap();
    assert_eq!(count(&storage), 1, "исходный вид");

    put(&["Read", "Posting"]);
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&file), &[]).unwrap();
    assert_eq!(count(&storage), 2, "точечное обновление");

    put(&["Read"]);
    run_index_extras(&repo, &mut storage).unwrap();
    assert_eq!(count(&storage), 1, "файл вернулся — вернулись и права");
}

/// Выгрузку Конфигуратора на время сменил проект EDT (переключили ветку), потом
/// она вернулась нетронутой: слой обязан быть от неё, а не от проекта EDT.
#[test]
fn возврат_выгрузки_после_проекта_edt_пересобирает_слой() {
    let rows = |st: &Storage| -> Vec<String> {
        let conn = st.conn();
        let mut stmt = conn
            .prepare(
                "SELECT full_name FROM metadata_objects
                 UNION ALL SELECT role_name || ' ' || object_name || ' ' || right_name FROM role_rights
                 ORDER BY 1",
            )
            .unwrap();
        let rows = stmt.query_map([], |r| r.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    };
    for pointwise in [false, true] {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        write_config_level_fixture(&repo);
        let mut storage = fresh_storage(&tmp);
        run_index_extras(&repo, &mut storage).unwrap();
        let expected = rows(&storage);
        assert!(!expected.is_empty(), "исходный вид");

        edt_stand(&repo);
        let marker = repo.join("src/Configuration/Configuration.mdo");
        let object = repo.join("src/Catalogs/Товары/Товары.mdo");
        if pointwise {
            run_incremental_extras(&repo, &mut storage, &[marker.clone(), object], &[]).unwrap();
        } else {
            run_index_extras(&repo, &mut storage).unwrap();
        }
        assert_ne!(rows(&storage), expected, "слой собран по проекту EDT");

        std::fs::remove_dir_all(repo.join("src")).unwrap();
        if pointwise {
            run_incremental_extras(&repo, &mut storage, &[], &[marker]).unwrap();
        } else {
            run_index_extras(&repo, &mut storage).unwrap();
        }
        assert_eq!(rows(&storage), expected, "точечно: {pointwise}");
    }
}

/// Файл, которого слой не читает, отметок не касается: иначе каждая правка
/// README оборачивалась бы полным пересбором на следующем запуске.
#[test]
fn посторонний_файл_не_сбрасывает_отметки_фаз() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    write_config_level_fixture(&repo);
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let marks = |st: &Storage| -> i64 {
        st.conn()
            .query_row(
                "SELECT COUNT(*) FROM index_state WHERE key LIKE 'extras_resume_%'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    let note = repo.join("README.md");
    write(&note, "Заметка");
    run_incremental_extras(&repo, &mut storage, &[note], &[]).unwrap();
    assert_eq!(marks(&storage), 2);

    let module = repo.join("CommonModules/Общий/Ext/Module.bsl");
    write(&module, "Процедура Проц() Экспорт\nКонецПроцедуры\n");
    run_incremental_extras(&repo, &mut storage, &[module], &[]).unwrap();
    assert_eq!(marks(&storage), 0);
}

#[test]
fn сбой_фазы_не_перепрыгивается_успехом_следующей() {
    let tmp = TempDir::new().unwrap();
    let storage = fresh_storage(&tmp);
    let conn = storage.conn();
    let resume = ExtrasResume::load(conn, 7);

    // Фаза 0 падает — отметки нет.
    resumable_phase(Some(&resume), conn, 0, "тест-0", "t0", || {
        anyhow::bail!("boom")
    });
    // Фаза 1 успешна, но двигать цепочку нельзя: фаза 0 не собрана.
    resumable_phase(Some(&resume), conn, 1, "тест-1", "t1", || Ok(()));
    assert_eq!(resume.done(), 0, "отметка не перескочила проваленную фазу");

    // Повтор: фазы идут строго по порядку, отметка растёт на единицу.
    resumable_phase(Some(&resume), conn, 0, "тест-0", "t0", || Ok(()));
    assert_eq!(resume.done(), 1, "повторный успех фазы 0 сдвинул цепочку");
    resumable_phase(Some(&resume), conn, 1, "тест-1", "t1", || Ok(()));
    assert_eq!(resume.done(), 2, "фаза 1 сдвинула цепочку следом за 0");
}

#[test]
fn edt_не_пишет_отметку_возобновления() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo
            .join("src")
            .join("Configuration")
            .join("Configuration.mdo"),
        r#"<?xml version="1.0"?><mdclass:Configuration xmlns:mdclass="x"/>"#,
    );
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let marker = |st: &Storage| -> i64 {
        st.conn()
            .query_row(
                "SELECT COUNT(*) FROM index_state WHERE key = 'extras_resume_done'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(
        marker(&storage),
        0,
        "EDT: отпечаток не покрывает .mdo — возобновление выключено"
    );
    // Повторный полный проход не падает и снова не ставит отметку.
    run_index_extras(&repo, &mut storage).unwrap();
    assert_eq!(marker(&storage), 0, "повторный проход EDT — тоже целиком");
}

/// D2: полный проход проставляет `sub_config` объектам расширения так же, как
/// инкрементальный: собственный (Native) объект — путь области, заимствованный
/// (Adopted) — `''` (база).
#[test]
fn full_scan_fills_sub_config_for_extension_objects() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("base").join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Базовый</Catalog><Catalog>Заимствованный</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("Catalogs").join("Базовый.xml"),
        r#"<MetaDataObject><Catalog uuid="r1"><Properties><Name>Базовый</Name></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo
            .join("base")
            .join("Catalogs")
            .join("Заимствованный.xml"),
        r#"<MetaDataObject><Catalog uuid="r2"><Properties><Name>Заимствованный</Name></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("ConfigDumpInfo.xml"),
        "<ConfigDumpInfo/>",
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Свой</Catalog><Catalog>Заимствованный</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Catalogs")
            .join("Свой.xml"),
        r#"<MetaDataObject><Catalog uuid="r3"><Properties><Name>Свой</Name><ObjectBelonging>Native</ObjectBelonging></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Catalogs")
            .join("Заимствованный.xml"),
        r#"<MetaDataObject><Catalog uuid="r2"><Properties><Name>Заимствованный</Name><ObjectBelonging>Adopted</ObjectBelonging></Properties></Catalog></MetaDataObject>"#,
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("ConfigDumpInfo.xml"),
        "<ConfigDumpInfo/>",
    );

    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();
    let sub = |full: &str| -> String {
        conn.query_row(
            "SELECT sub_config FROM metadata_objects WHERE full_name = ?",
            params![full],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(sub("Catalog.Базовый"), "", "объект базы — владелец ''");
    assert_eq!(
        sub("Catalog.Заимствованный"),
        "",
        "заимствованный (Adopted) объект — владелец база"
    );
    assert_eq!(
        sub("Catalog.Свой"),
        "extensions/EF_A",
        "собственный (Native) объект расширения — владелец-область"
    );
}

/// Снимок XML-обращений (`metadata_code_usages` строки .xml) для сравнения
/// полного пересбора и инкремента.
fn snapshot_xml_usages(
    conn: &rusqlite::Connection,
) -> Vec<(String, String, Option<String>, String)> {
    let mut s = conn
        .prepare(
            "SELECT object_ref, usage_kind, member_path, file_path FROM metadata_code_usages \
             WHERE repo = ? AND lower(file_path) LIKE '%.xml' ORDER BY object_ref, usage_kind, file_path",
        )
        .unwrap();
    let rows = s
        .query_map(params![REPO_DEFAULT], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap();
    rows.map(|x| x.unwrap()).collect()
}

/// D1: правка XML формы инкрементально обновляет XML-обращения
/// (`CommonPicture.X`, `style:X`) ровно как полный пересбор.
#[test]
fn incremental_xml_form_change_matches_full_for_code_usages() {
    let cfg = r#"<MetaDataObject><Configuration><ChildObjects><Catalog>К</Catalog></ChildObjects></Configuration></MetaDataObject>"#;
    let form_v1 = r#"<Form><TextColor>style:ПервыйЦвет</TextColor></Form>"#;
    let form_v2 = r#"<Form><Picture><xr:Ref>CommonPicture.Второй</xr:Ref></Picture><TextColor>style:НовыйЦвет</TextColor></Form>"#;
    let form_rel = "Catalogs/К/Forms/Ф/Ext/Form.xml";

    // truth: репо сразу в версии v2, полный пересбор.
    let tmp_t = TempDir::new().unwrap();
    let repo_t = tmp_t.path().join("repo");
    write(&repo_t.join("Configuration.xml"), cfg);
    write(&repo_t.join(form_rel), form_v2);
    let mut st_t = fresh_storage(&tmp_t);
    run_index_extras(&repo_t, &mut st_t).unwrap();

    // incr: v1 → полный пересбор → правка формы на v2 → инкремент одного файла.
    let tmp_i = TempDir::new().unwrap();
    let repo_i = tmp_i.path().join("repo");
    write(&repo_i.join("Configuration.xml"), cfg);
    let form_path = repo_i.join(form_rel);
    write(&form_path, form_v1);
    let mut st_i = fresh_storage(&tmp_i);
    run_index_extras(&repo_i, &mut st_i).unwrap();
    write(&form_path, form_v2);
    run_incremental_extras(&repo_i, &mut st_i, std::slice::from_ref(&form_path), &[]).unwrap();

    assert_eq!(
        snapshot_xml_usages(st_i.conn()),
        snapshot_xml_usages(st_t.conn()),
        "XML-обращения после инкремента != полному пересбору"
    );
    assert!(
        snapshot_xml_usages(st_i.conn())
            .iter()
            .any(|(r, k, _, _)| r == "CommonPicture.Второй" && k == "common_picture"),
        "форма v2 обязана дать common_picture"
    );
}

/// E12(a): `ConfigDumpInfo.xml` НЕ является источником XML-ссылок, даже если
/// внутри есть `CommonPicture.X` (опись — перечень ИМЁН объектов). Проверка на
/// НЕпустом файле (пустой файл ничего бы не доказал).
#[test]
fn config_dump_info_is_not_an_xml_usage_source() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("ConfigDumpInfo.xml"),
        "<ConfigDumpInfo><ConfigVersions><Metadata><Picture>CommonPicture.Секрет</Picture>\
         </Metadata></ConfigVersions></ConfigDumpInfo>",
    );
    let form_rel = "Catalogs/А/Forms/Ф/Ext/Form.xml";
    write(
        &repo.join(form_rel),
        "<Form><Picture><xr:Ref>CommonPicture.Настоящий</xr:Ref></Picture></Form>",
    );
    let got = collect_xml_usages(&repo);
    let refs: Vec<(String, String)> = got
        .iter()
        .flat_map(|(p, us)| us.iter().map(move |u| (p.clone(), u.object_ref.clone())))
        .collect();
    assert!(
        refs.iter()
            .any(|(p, r)| p == form_rel && r == "CommonPicture.Настоящий"),
        "обычная форма обязана дать ссылку: {refs:?}"
    );
    assert!(
        !refs.iter().any(|(_, r)| r == "CommonPicture.Секрет"),
        "ConfigDumpInfo.xml не должен быть источником ссылок: {refs:?}"
    );
}

/// E12(b): повторный полный проход XML-фазы идемпотентен (строки не двоятся и
/// не меняются).
#[test]
fn xml_phase_is_idempotent_on_repeated_full_pass() {
    let cfg = r#"<MetaDataObject><Configuration><ChildObjects><Catalog>К</Catalog></ChildObjects></Configuration></MetaDataObject>"#;
    let form_rel = "Catalogs/К/Forms/Ф/Ext/Form.xml";
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(&repo.join("Configuration.xml"), cfg);
    write(
        &repo.join(form_rel),
        r#"<Form><Picture><xr:Ref>CommonPicture.П</xr:Ref></Picture><TextColor>style:Ц</TextColor></Form>"#,
    );
    let mut st = fresh_storage(&tmp);
    run_index_extras(&repo, &mut st).unwrap();
    let once = snapshot_xml_usages(st.conn());
    assert!(once
        .iter()
        .any(|(r, k, _, _)| r == "CommonPicture.П" && k == "common_picture"));
    assert!(once
        .iter()
        .any(|(r, k, _, _)| r == "StyleItem.Ц" && k == "style_item"));
    run_index_extras(&repo, &mut st).unwrap();
    let twice = snapshot_xml_usages(st.conn());
    assert_eq!(
        once, twice,
        "повторный полный проход не должен менять XML-обращения"
    );
}

/// E12(c): удаление XML-файла сносит его usage-строки.
#[test]
fn xml_usage_rows_removed_when_file_deleted() {
    let cfg = r#"<MetaDataObject><Configuration><ChildObjects><Catalog>К</Catalog></ChildObjects></Configuration></MetaDataObject>"#;
    let form_rel = "Catalogs/К/Forms/Ф/Ext/Form.xml";
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(&repo.join("Configuration.xml"), cfg);
    let form_path = repo.join(form_rel);
    write(
        &form_path,
        r#"<Form><Picture><xr:Ref>CommonPicture.П</xr:Ref></Picture></Form>"#,
    );
    let mut st = fresh_storage(&tmp);
    run_index_extras(&repo, &mut st).unwrap();
    assert!(
        snapshot_xml_usages(st.conn())
            .iter()
            .any(|(_, _, _, p)| p == form_rel),
        "до удаления строка есть"
    );
    std::fs::remove_file(&form_path).unwrap();
    run_incremental_extras(&repo, &mut st, &[], std::slice::from_ref(&form_path)).unwrap();
    assert!(
        !snapshot_xml_usages(st.conn())
            .iter()
            .any(|(_, _, _, p)| p == form_rel),
        "строки удалённого XML должны быть снесены"
    );
}

fn set_func_body(conn: &rusqlite::Connection, file_id: i64, name: &str, args: &str, body: &str) {
    conn.execute(
        "INSERT INTO functions (file_id, name, args, body) VALUES (?, ?, ?, ?)",
        params![file_id, name, args, body],
    )
    .unwrap();
}

const MV_FILES: &str = "CommonModules/Файлы/Ext/Module.bsl";
const MV_COMMON: &str = "CommonModules/ОбщегоНазначения/Ext/Module.bsl";
const MV_ASSIGN: &str = "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");";
const MV_BARE_BRANCHES: &str = "CommonModules/ГолаяДвеВетки/Ext/Module.bsl";
const MV_CLIENT: &str = "CommonModules/ОбщегоНазначенияКлиент/Ext/Module.bsl";
const MV_BRANCH_IN_TEXT: &str = "CommonModules/ВеткаВТексте/Ext/Module.bsl";
const MV_BRANCH_IN_ONE: &str = "CommonModules/ВеткаВОднойИзДвух/Ext/Module.bsl";
const MV_BRANCH_UNDER_IF: &str = "CommonModules/ВеткаПодЕсли/Ext/Module.bsl";
const MV_BRANCH_IN_REGION: &str = "CommonModules/ВеткаВОбласти/Ext/Module.bsl";
const MV_BRANCH_AS_REGION_NAME: &str = "CommonModules/ВеткаИменемОбласти/Ext/Module.bsl";
const MV_BRANCH_AS_PARAMETER: &str = "CommonModules/ВеткаИменемПараметра/Ext/Module.bsl";
const MV_BRANCH_AS_VARIABLE: &str = "CommonModules/ВеткаИменемПеременной/Ext/Module.bsl";

/// Серверная фабрика БСП: имя `"Вид.Имя"` отдаёт модуль менеджера.
const MV_SERVER_FACTORY: &str = "Функция ОбщийМодуль(Имя) Экспорт\n\tЕсли СтрЧислоВхождений(Имя, \".\") = 1 Тогда\n\t\tВозврат СерверныйМодульМенеджера(Имя);\n\tКонецЕсли;\n\tВозврат Вычислить(Имя);\nКонецФункции";
const MV_SERVER_FACTORY_EN: &str = "Function CommonModule(Name) Export\n\tIf StrOccurrenceCount(Name, \".\") = 1 Then\n\t\tReturn ServerManagerModule(Name);\n\tEndIf;\n\tReturn Eval(Name);\nEndFunction";
/// Клиентская фабрика БСП: ветки модуля менеджера нет.
const MV_CLIENT_FACTORY: &str =
    "Функция ОбщийМодуль(Имя) Экспорт\n\tМодуль = Вычислить(Имя);\n\tВозврат Модуль;\nКонецФункции";
const MV_CLIENT_FACTORY_EN: &str =
    "Function CommonModule(Name) Export\n\tModule = Eval(Name);\n\tReturn Module;\nEndFunction";

/// Английская фабрика — в модуле с `/Common` в имени (`Common`, `CommonClient`).
fn mv_english_factory(path: &str) -> bool {
    path.contains("/Common/") || path.contains("/CommonClient/")
}

/// Фабрика `ОбщийМодуль` / `CommonModule` с веткой модуля менеджера.
fn mv_server_factory(conn: &rusqlite::Connection, path: &str) {
    let (name, body) = if mv_english_factory(path) {
        ("CommonModule", MV_SERVER_FACTORY_EN)
    } else {
        ("ОбщийМодуль", MV_SERVER_FACTORY)
    };
    set_func_body(conn, ensure_file(conn, path), name, "(Имя) Экспорт", body);
}

/// Фабрика `ОбщийМодуль` / `CommonModule` без ветки модуля менеджера.
fn mv_client_factory(conn: &rusqlite::Connection, path: &str) {
    let (name, body) = if mv_english_factory(path) {
        ("CommonModule", MV_CLIENT_FACTORY_EN)
    } else {
        ("ОбщийМодуль", MV_CLIENT_FACTORY)
    };
    set_func_body(conn, ensure_file(conn, path), name, "(Имя) Экспорт", body);
}

/// Общие модули фикстуры правила (е): путь и экспортные процедуры.
const MV_MODULES: [(&str, &[&str]); 14] = [
    (MV_FILES, &["Открыть", "Закрыть"]),
    ("CommonModules/Печать/Ext/Module.bsl", &["Открыть"]),
    ("CommonModules/Отчёты/Ext/Module.bsl", &["Открыть"]),
    ("CommonModules/Files/Ext/Module.bsl", &["Open"]),
    ("cfgA/CommonModules/Двойной/Ext/Module.bsl", &["Открыть"]),
    ("cfgB/CommonModules/Двойной/Ext/Module.bsl", &["Открыть"]),
    ("cfgA/CommonModules/Утилиты/Ext/Module.bsl", &["Открыть"]),
    ("cfgB/CommonModules/утилиты/Ext/Module.bsl", &["Закрыть"]),
    // Модули, у которых в расширении есть своя часть кода.
    ("CommonModules/Цены/Ext/Module.bsl", &["Открыть"]),
    ("ext/CommonModules/Цены/Ext/Module.bsl", &["д_Своя"]),
    ("Catalogs/Склады/Ext/ManagerModule.bsl", &["Открыть"]),
    ("ext/Catalogs/Склады/Ext/ManagerModule.bsl", &["д_Своя"]),
    (
        "CommonModules/Внешний/CommonModules/Глубокий/Ext/Module.bsl",
        &["Открыть"],
    ),
    (TEST_OBJ, &["Открыть"]),
];

fn seed_module_variable_modules(conn: &rusqlite::Connection) {
    for (path, procs) in MV_MODULES {
        let id = ensure_file(conn, path);
        for p in procs {
            set_func(conn, id, p, "() Экспорт");
        }
    }
    mv_server_factory(conn, MV_COMMON);
    mv_server_factory(conn, "CommonModules/Common/Ext/Module.bsl");
    mv_client_factory(conn, MV_CLIENT);
    mv_client_factory(conn, "CommonModules/CommonClient/Ext/Module.bsl");
    // Имя ветки менеджера только в комментарии и в строке.
    set_func_body(
        conn,
        ensure_file(conn, MV_BRANCH_IN_TEXT),
        "ОбщийМодуль",
        "(Имя) Экспорт",
        "Функция ОбщийМодуль(Имя) Экспорт\n\t// Возврат СерверныйМодульМенеджера(Имя);\n\tТекст = \"СерверныйМодульМенеджера(Имя)\";\n\tВозврат Вычислить(Имя);\nКонецФункции",
    );
    // Одноимённые фабрики двух конфигураций: ветка менеджера только у одной.
    mv_server_factory(conn, "cfgA/CommonModules/Фабрика3/Ext/Module.bsl");
    mv_client_factory(conn, "cfgB/CommonModules/фабрика3/Ext/Module.bsl");
    mv_client_factory(conn, "cfgA/CommonModules/Фабрика4/Ext/Module.bsl");
    mv_server_factory(conn, "cfgB/CommonModules/фабрика4/Ext/Module.bsl");
    // Ветка менеджера под `#Если Сервер`: у клиентского вызова не исполняется.
    set_func_body(
        conn,
        ensure_file(conn, MV_BRANCH_UNDER_IF),
        "ОбщийМодуль",
        "(Имя) Экспорт",
        "Функция ОбщийМодуль(Имя) Экспорт
#Если Сервер Тогда
	Если СтрЧислоВхождений(Имя, \".\") = 1 Тогда
		Возврат СерверныйМодульМенеджера(Имя);
	КонецЕсли;
#КонецЕсли
	Возврат Вычислить(Имя);
КонецФункции",
    );
    // Строки `#Область` / `#КонецОбласти` не директива: ветка внутри области
    // засчитывается, а имя области кодом не считается.
    set_func_body(
        conn,
        ensure_file(conn, MV_BRANCH_IN_REGION),
        "ОбщийМодуль",
        "(Имя) Экспорт",
        "Функция ОбщийМодуль(Имя) Экспорт
#Область Менеджер
	Если СтрЧислоВхождений(Имя, \".\") = 1 Тогда
		Возврат СерверныйМодульМенеджера(Имя);
	КонецЕсли;
#КонецОбласти
	Возврат Вычислить(Имя);
КонецФункции",
    );
    set_func_body(
        conn,
        ensure_file(conn, MV_BRANCH_AS_REGION_NAME),
        "ОбщийМодуль",
        "(Имя) Экспорт",
        "Функция ОбщийМодуль(Имя) Экспорт
#Область СерверныйМодульМенеджера
	Возврат Вычислить(Имя);
#КонецОбласти
КонецФункции",
    );
    // Имя ветки у параметра и переменной, вызова нет.
    set_func_body(
        conn,
        ensure_file(conn, MV_BRANCH_AS_PARAMETER),
        "ОбщийМодуль",
        "(СерверныйМодульМенеджера) Экспорт",
        "Функция ОбщийМодуль(СерверныйМодульМенеджера) Экспорт
	Возврат Вычислить(СерверныйМодульМенеджера);
КонецФункции",
    );
    // Имя ветки у локальной переменной: перед `=`, `)`, `.` и `;`, вызова нет.
    set_func_body(
        conn,
        ensure_file(conn, MV_BRANCH_AS_VARIABLE),
        "ОбщийМодуль",
        "(Имя) Экспорт",
        "Функция ОбщийМодуль(Имя) Экспорт
	СерверныйМодульМенеджера = Новый Структура(\"Имя\", Имя);
	Модуль = Вычислить(СерверныйМодульМенеджера.Имя);
	Если Модуль = Неопределено Тогда
		Возврат СерверныйМодульМенеджера;
	КонецЕсли;
	Возврат Модуль;
КонецФункции",
    );
    // Две функции под `#Если`: ветка менеджера только у второй.
    let one_branch = ensure_file(conn, MV_BRANCH_IN_ONE);
    set_func_body(
        conn,
        one_branch,
        "ОбщийМодуль",
        "(Имя) Экспорт",
        MV_CLIENT_FACTORY,
    );
    set_func_body(
        conn,
        one_branch,
        "ОбщийМодуль",
        "(Имя) Экспорт",
        MV_SERVER_FACTORY,
    );
    let two = ensure_file(conn, "CommonModules/ДваПараметра/Ext/Module.bsl");
    set_func(conn, two, "ОбщийМодуль", "(Имя, Подмена) Экспорт");
    let mixed = ensure_file(conn, "CommonModules/СмешанныйРегистр/Ext/Module.bsl");
    set_func(conn, mixed, "Общиймодуль", "(Имя) Экспорт");
    for (path, args) in [
        (
            "cfgA/CommonModules/Фабрика2/Ext/Module.bsl",
            "(Имя) Экспорт",
        ),
        (
            "cfgB/CommonModules/фабрика2/Ext/Module.bsl",
            "(Имя, Режим) Экспорт",
        ),
    ] {
        let id = ensure_file(conn, path);
        set_func(conn, id, "ОбщийМодуль", args);
    }
    // Фабрика не в общем модуле: модуль менеджера справочника `CommonModules`.
    let manager = ensure_file(conn, "Catalogs/CommonModules/Ext/ManagerModule.bsl");
    set_func(conn, manager, "ОбщийМодуль", "(Имя) Экспорт");
    let upper = ensure_file(conn, "CommonModules/ВерхнийРегистр/Ext/Module.bsl");
    set_func(conn, upper, "ОБЩИЙМОДУЛЬ", "(Имя) Экспорт");
    // Экспортная и неэкспортная функции под `#Если`; голая форма — в этом модуле.
    let bare = ensure_file(conn, MV_BARE_BRANCHES);
    set_func(conn, bare, "ОбщийМодуль", "(Имя) Экспорт");
    set_func(conn, bare, "ОбщийМоДуль", "(Имя, Режим = 0)");
    // Две функции под `#Если`: ключ имени один, сигнатуры разные.
    let branches = ensure_file(conn, "CommonModules/ДвеВетки/Ext/Module.bsl");
    set_func(conn, branches, "ОбщийМоДуль", "(Имя, Режим = 0) Экспорт");
    set_func(conn, branches, "ОбщийМодуль", "(Имя) Экспорт");
    let app = ensure_file(conn, "Ext/ManagedApplicationModule.bsl");
    conn.execute(
        "INSERT INTO variables (file_id, name, value) VALUES (?1, 'ГМ', 'Экспорт'), (?1, 'Приватная', NULL)",
        params![app],
    )
    .unwrap();
}

/// Случай табличного теста правила (е): процедура `П` с телом `body` (без
/// заголовка, если он не дан) в модуле `Documents/<id>/Ext/ObjectModule.bsl`
/// или в `file` вызывает `callee`; `expect` — ожидаемый адрес.
struct MvCase {
    id: &'static str,
    body: &'static str,
    callee: &'static str,
    expect: Option<&'static str>,
    file: Option<&'static str>,
    /// Переменная модуля (`Перем` вне процедур) в модуле вызывающего.
    module_var: Option<&'static str>,
    /// Тело второй процедуры `П` в том же модуле.
    twin: Option<&'static str>,
}

/// `М.Открыть` с адресом `Файлы.Открыть`.
const fn yes(id: &'static str, body: &'static str) -> MvCase {
    MvCase {
        id,
        body,
        callee: "М.Открыть",
        expect: Some("CommonModules/Файлы/Ext/Module.bsl::Открыть"),
        file: None,
        module_var: None,
        twin: None,
    }
}

/// `М.Открыть` без адреса.
const fn no(id: &'static str, body: &'static str) -> MvCase {
    MvCase {
        expect: None,
        ..yes(id, body)
    }
}

fn mv_caller_path(c: &MvCase) -> String {
    c.file.map_or_else(
        || format!("Documents/{}/Ext/ObjectModule.bsl", c.id),
        str::to_string,
    )
}

/// Прогнать случаи на одной базе и вернуть расхождения с ожидаемым.
fn run_module_variable_cases(cases: &[MvCase]) -> Vec<String> {
    run_module_variable_cases_with(&[], cases)
}

/// То же с дополнительными общими модулями `modules` (процедура `Открыть`).
fn run_module_variable_cases_with(modules: &[&str], cases: &[MvCase]) -> Vec<String> {
    use rusqlite::OptionalExtension;
    let wrap = |body: &str| {
        if body.starts_with("Процедура") {
            body.to_string()
        } else {
            format!("Процедура П()\n{body}\nКонецПроцедуры")
        }
    };
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    {
        let conn = st.conn();
        seed_module_variable_modules(conn);
        for path in modules {
            let id = ensure_file(conn, path);
            set_func(conn, id, "Открыть", "() Экспорт");
        }
        for c in cases {
            let id = ensure_file(conn, &mv_caller_path(c));
            set_func_body(conn, id, "П", "()", &wrap(c.body));
            if let Some(twin) = c.twin {
                set_func_body(conn, id, "П", "()", &wrap(twin));
            }
            if let Some(var) = c.module_var {
                conn.execute(
                    "INSERT INTO variables (file_id, name) VALUES (?, ?)",
                    params![id, var],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO calls (file_id, caller, callee, line) VALUES (?, 'П', ?, 1)",
                params![id, c.callee],
            )
            .unwrap();
        }
    }
    run_index_extras(&repo, &mut st).unwrap();
    let mut wrong = Vec::new();
    for c in cases {
        let got: Option<String> = st
            .conn()
            .query_row(
                "SELECT callee_proc_key FROM proc_call_graph WHERE call_type = 'direct' \
                 AND caller_proc_key = ?1 AND callee_proc_name = ?2",
                params![format!("{}::П", mv_caller_path(c)), c.callee],
                |r| r.get(0),
            )
            .optional()
            .unwrap()
            .flatten();
        if got.as_deref() != c.expect {
            wrong.push(format!("{}: ждали {:?}, получили {got:?}", c.id, c.expect));
        }
    }
    wrong
}

#[test]
fn local_module_factory_and_parameter_edges() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    let conn = st.conn();
    seed_module_variable_modules(conn);
    let path = "DataProcessors/Exchange/Ext/ObjectModule.bsl";
    let id = ensure_file(conn, path);
    set_func_body(
        conn,
        id,
        "CommonModule",
        "(Name)",
        "Function CommonModule(Name) Return Common.CommonModule(Name); EndFunction",
    );
    set_func_body(
        conn,
        id,
        "Run",
        "()",
        r#"Procedure Run()
        M = CommonModule("Files");
        M.Open();
        F = Common.CommonModule("Files");
        Handle(Pair(1,2), F);
        Handle(0, F);
        EndProcedure"#,
    );
    set_func_body(
        conn,
        id,
        "Handle",
        "(X, Target)",
        "Procedure Handle(X, Target) Target.Open(); EndProcedure",
    );
    set_calls(
        conn,
        id,
        &[
            ("Run", "CommonModule"),
            ("Run", "M.Open"),
            ("Run", "Common.CommonModule"),
            ("Run", "Handle"),
            ("Handle", "Target.Open"),
        ],
    );
    run_index_extras(&repo, &mut st).unwrap();
    let conn = st.conn();
    let expected = snapshot_direct_keys(conn);
    let resolved = |rows: &[(String, String, String)], receiver: &str| {
        rows.iter().any(|(caller, method, key)| {
            caller.starts_with(path)
                && method == receiver
                && key == "CommonModules/Files/Ext/Module.bsl::Open"
        })
    };
    assert!(resolved(&expected, "M.Open"));
    assert!(resolved(&expected, "Target.Open"));
    // Индекс прежних правил помечен другим значением и перерешается один раз.
    conn.execute(
        "UPDATE module_variable_state SET key = '1' WHERE kind = 'receivers'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE proc_call_graph SET callee_proc_key = NULL WHERE callee_proc_name = 'M.Open'",
        [],
    )
    .unwrap();
    upgrade_module_receivers(conn).unwrap();
    assert_eq!(snapshot_direct_keys(conn), expected);
    // Simulate the old, pruned graph and verify that the second upgrade is a no-op.
    conn.execute_batch(
        "DELETE FROM module_variable_state WHERE kind='receivers';
        DELETE FROM module_variable_users WHERE qualifier GLOB '@*';
        DELETE FROM proc_call_graph WHERE callee_proc_name IN ('Target.Open','M.Open');",
    )
    .unwrap();
    upgrade_module_receivers(conn).unwrap();
    assert_eq!(snapshot_direct_keys(conn), expected);
    let before = conn.total_changes();
    upgrade_module_receivers(conn).unwrap();
    assert_eq!(conn.total_changes(), before);

    // Both calls are individually resolvable but disagree on the module.
    let original: String = conn
        .query_row(
            "SELECT body FROM functions WHERE file_id=?1 AND name='Run'",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    let conflict = original.replace(
        "Handle(0, F);",
        r#"G = Common.CommonModule("Other"); Handle(0, G);"#,
    );
    conn.execute(
        "UPDATE functions SET body=?1 WHERE file_id=?2 AND name='Run'",
        params![conflict, id],
    )
    .unwrap();
    run_incremental_extras(&repo, &mut st, &[repo.join(path)], &[]).unwrap();
    assert!(!snapshot_direct_keys(st.conn())
        .iter()
        .any(|(caller, method, _)| caller.starts_with(path) && method == "Target.Open"));
    let conn = st.conn();
    conn.execute(
        "UPDATE functions SET body=?1 WHERE file_id=?2 AND name='Run'",
        params![original, id],
    )
    .unwrap();
    set_func_body(
        conn,
        id,
        "Other",
        "(Unknown)",
        "Procedure Other(Unknown) Handle(1,Unknown); EndProcedure",
    );
    conn.execute(
        "INSERT INTO calls(file_id,caller,callee,line) VALUES (?1,'Other','Handle',1)",
        [id],
    )
    .unwrap();
    run_incremental_extras(&repo, &mut st, &[repo.join(path)], &[]).unwrap();
    let changed = snapshot_direct_keys(st.conn());
    assert!(!resolved(&changed, "Target.Open"));
    assert!(resolved(&changed, "M.Open"));
    run_index_extras(&repo, &mut st).unwrap();
    assert_eq!(changed, snapshot_direct_keys(st.conn()));
}

#[test]
fn module_variable_calls_get_address() {
    let cases = [
        // Метод экспортирует только один из одноимённых модулей (#150).
        MvCase {
            expect: Some("cfgA/CommonModules/Утилиты/Ext/Module.bsl::Открыть"),
            ..yes(
                "одноимённый модуль без метода",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\nМ.Открыть();",
            )
        },
        MvCase {
            expect: Some("CommonModules/Цены/Ext/Module.bsl::Открыть"),
            ..yes(
                "в расширении свой код общего модуля",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Цены\");\nМ.Открыть();",
            )
        },
        MvCase {
            callee: "М.д_Своя",
            expect: Some("ext/CommonModules/Цены/Ext/Module.bsl::д_Своя"),
            ..yes(
                "метод есть только в расширении",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Цены\");\nМ.д_Своя();",
            )
        },
        MvCase {
            expect: Some("Catalogs/Склады/Ext/ManagerModule.bsl::Открыть"),
            ..yes(
                "в расширении свой код модуля менеджера",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Склады\");\nМ.Открыть();",
            )
        },
        yes(
            "сначала Неопределено",
            "М = Неопределено;\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        MvCase {
            callee: "M.Open",
            expect: Some("CommonModules/Files/Ext/Module.bsl::Open"),
            ..yes(
                "сначала Undefined, затем вызов внутри If",
                "M = Undefined;\nIf Enabled Then\n\tM = Common.CommonModule(\"Files\");\n\tM.Open();\nEndIf;",
            )
        },
        yes(
            "условие",
            "Если Истина Тогда\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\n\tМ.Открыть();\nКонецЕсли;",
        ),
        MvCase {
            callee: "МОДУЛЬ.открыть",
            ..yes(
                "регистр",
                "модуль = общегоназначения.общиймодуль(\"ФАЙЛЫ\");\nМОДУЛЬ.открыть();",
            )
        },
        yes(
            "регистр кириллицы вперемешку",
            "М = ОбщегоНазначения.ОбщиЙМоДуЛь(\"Файлы\");\nМ.Открыть();",
        ),
        MvCase {
            callee: "Мои\u{306}.Открыть",
            expect: Some("CommonModules/Отчёты/Ext/Module.bsl::Открыть"),
            ..yes(
                "NFD",
                "Мои\u{306} = ОбщегоНазначения.ОбщийМодуль(\"Отче\u{308}ты\");\nМои\u{306}.Открыть();",
            )
        },
        MvCase {
            callee: "M.Open",
            expect: Some("CommonModules/Files/Ext/Module.bsl::Open"),
            ..yes(
                "английский",
                "Var M;\nIf True Then\n\tM = Common.CommonModule(\"Files\")\nEndIf;\nM.Open();",
            )
        },
        yes(
            "область",
            "#Область Основная\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\n#КонецОбласти\nМ.Открыть();",
        ),
        yes(
            "метка",
            "~Начало:\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        yes(
            "тот же литерал дважды",
            "Если Истина Тогда\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nИначе\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"файлы\");\nКонецЕсли;\nМ.Открыть();",
        ),
        yes(
            "аргумент конструктора",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nС = Новый Структура(\"Модуль\", М);\nМ.Открыть();",
        ),
        yes(
            "проверка после присваивания",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nЕсли М <> Неопределено Тогда\n\tМ.Открыть();\nКонецЕсли;",
        ),
        MvCase {
            expect: Some("CommonModules/Печать/Ext/Module.bsl::Открыть"),
            ..yes(
                "оператор после КонецЕсли без точки с запятой",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nЕсли Истина Тогда\n\tФ();\nКонецЕсли\nМ = ОбщегоНазначения.ОбщийМодуль(\"Печать\");\nМ.Открыть();",
            )
        },
        MvCase {
            expect: Some("CommonModules/Печать/Ext/Module.bsl::Открыть"),
            ..yes(
                "Перем без точки с запятой",
                "Перем М\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ = ОбщегоНазначения.ОбщийМодуль(\"Печать\");\nМ.Открыть();",
            )
        },
        yes(
            "параметр",
            "Процедура П(М)\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();\nКонецПроцедуры",
        ),
        yes(
            "Вставка",
            "#Вставка\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\n#КонецВставки\nМ.Открыть();",
        ),
        yes(
            "If",
            "#If Server Then\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\n#EndIf\nМ.Открыть();",
        ),
        yes(
            "директива в стороне от вызова",
            "#Если Клиент Тогда\n\tА = 1;\n#Иначе\n\tА = 2;\n#КонецЕсли\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        yes(
            "вызов внутри директивы",
            "#Если Сервер Или ВнешнееСоединение Тогда\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();\n#КонецЕсли",
        ),
        yes(
            "Выполнить после вызова",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();\nВыполнить(Текст);",
        ),
        yes(
            "Выполнить до присваивания",
            "Выполнить(Текст);\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        yes(
            "передача аргументом после вызова",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();\nПодменить(М);",
        ),
        yes(
            "чужое значение после вызова",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();\nМ = ДругойОбъект();",
        ),
        yes(
            "чужое значение в другой ветке",
            "Если Истина Тогда\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nИначе\n\tМ = ДругойОбъект();\nКонецЕсли;\nМ.Открыть();",
        ),
        yes(
            "другой модуль до возврата",
            "Если Истина Тогда\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Печать\");\n\tВозврат;\nИначе\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nКонецЕсли;\nМ.Открыть();",
        ),
        yes(
            "присваивание в конце цикла",
            "М = Неопределено;\nПока Истина Цикл\n\tЕсли М <> Неопределено Тогда\n\t\tМ.Открыть();\n\tКонецЕсли;\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nКонецЦикла;",
        ),
        yes(
            "вызов в обработчике исключения",
            "Попытка\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\n\tСделать();\n\tМ = Неопределено;\nИсключение\n\tМ.Открыть();\nКонецПопытки;",
        ),
        yes(
            "переход по метке",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nПерейти ~Конец;\n~Конец:\nМ.Открыть();",
        ),
        yes(
            "код под Удаление исключён",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\n#Удаление\nМ = ОбщегоНазначения.ОбщийМодуль(\"Печать\");\n#КонецУдаления\nМ.Открыть();",
        ),
        yes(
            "член объекта с тем же именем",
            "Х = Объект.М;\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        yes(
            "метод объекта Выполнить",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nЗапрос.Выполнить();\nМ.Открыть();",
        ),
        MvCase {
            file: Some(MV_COMMON),
            ..yes(
                "голая форма в своём модуле",
                "М = ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
            )
        },
        yes(
            "функция объявлена в другом регистре",
            "М = СмешанныйРегистр.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        yes(
            "функция объявлена в верхнем регистре",
            "М = ВерхнийРегистр.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        yes(
            "затенён другой квалификатор",
            "Common = 1;\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        MvCase {
            callee: "Приватная.Открыть",
            ..yes(
                "неэкспортная переменная модуля приложения",
                "Приватная = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nПриватная.Открыть();",
            )
        },
        MvCase {
            module_var: Some("М"),
            ..yes(
                "своя Перем при переменной модуля",
                "Перем М;\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
            )
        },
        // В модуле формы правило (д) иначе привязало бы вызов к одноимённому
        // методу модуля объекта.
        MvCase {
            file: Some(TEST_FORM),
            ..yes(
                "модуль формы",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
            )
        },
    ];
    let mut wrong = run_module_variable_cases(&cases);
    // Общий модуль `Ext` в обеих раскладках; по одному на базу, иначе имя
    // неоднозначно.
    for (module, expect) in [
        (
            "src/CommonModules/Ext/Module.bsl",
            "src/CommonModules/Ext/Module.bsl::Открыть",
        ),
        (
            "CommonModules/Ext/Ext/Module.bsl",
            "CommonModules/Ext/Ext/Module.bsl::Открыть",
        ),
    ] {
        let case = MvCase {
            expect: Some(expect),
            ..yes(
                "модуль Ext",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Ext\");\nМ.Открыть();",
            )
        };
        wrong.extend(run_module_variable_cases_with(&[module], &[case]));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn module_variable_calls_stay_without_address() {
    let cases = [
        no(
            "разные литералы",
            "Если Истина Тогда\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nИначе\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Печать\");\nКонецЕсли;\nМ.Открыть();",
        ),
        no(
            "сброс после присваивания модуля",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ = Неопределено;\nМ.Открыть();",
        ),
        no(
            "вызов после начального Неопределено, но до присваивания модуля",
            "М = Неопределено;\nМ.Открыть();\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");",
        ),
        no(
            "вызов до присваивания",
            "М.Открыть();\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");",
        ),
        no(
            "переменная цикла",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nДля Каждого М Из Список Цикл\n\tМ.Открыть();\nКонецЦикла;",
        ),
        no(
            "метод чужого объекта",
            "М = Объект.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        no(
            "голая форма в чужом модуле",
            "М = ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        no(
            "сравнение в правой части",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\") <> Неопределено;\nМ.Открыть();",
        ),
        no(
            "сравнение справа от присваивания",
            "Р = М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        no(
            "сравнение после Если",
            "Если М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\") Тогда\n\tМ.Открыть();\nКонецЕсли;",
        ),
        no(
            "пустой литерал",
            "М = ОбщегоНазначения.ОбщийМодуль(\"\");\nМ.Открыть();",
        ),
        no(
            "склейка",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Фай\" + \"лы\");\nМ.Открыть();",
        ),
        no(
            "второй аргумент",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\", Истина);\nМ.Открыть();",
        ),
        no(
            "метод результата",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\").Открыть();\nМ.Открыть();",
        ),
        no(
            "комментарий и строка",
            "// М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nТ = \"М = ОбщегоНазначения.ОбщийМодуль(\"\"Файлы\"\")\";\nМ.Открыть();",
        ),
        no(
            "передача аргументом",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nПодменить(М);\nМ.Открыть();",
        ),
        no(
            "Выполнить",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nВыполнить(\"М = ОбщегоНазначения.ОбщийМодуль(\"\"Печать\"\")\");\nМ.Открыть();",
        ),
        no(
            "неоднозначный модуль",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Двойной\");\nМ.Открыть();",
        ),
        no(
            "Выполнить в другой строке",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nТекст = \"Подменить(М)\";\nВыполнить(Текст);\nМ.Открыть();",
        ),
        no(
            "Вычислить",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nХ = Вычислить(\"Подменить(М)\");\nМ.Открыть();",
        ),
        no(
            "присваивание, разорванное директивой",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Печать\");\nМ\n#Если Сервер Тогда\n= ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\n#Иначе\n= ОбщегоНазначения.ОбщийМодуль(\"Печать\");\n#КонецЕсли\nМ.Открыть();",
        ),
        MvCase {
            module_var: Some("М"),
            ..no(
                "Перем под Если",
                "#Если Клиент Тогда\nПерем М;\n#КонецЕсли\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nИнициализировать();\nМ.Открыть();",
            )
        },
        no(
            "функция с двумя параметрами",
            "М = ДваПараметра.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        no(
            "фабрика другой сигнатуры в другой конфигурации",
            "М = Фабрика2.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        no(
            "у функции две сигнатуры",
            "М = ДвеВетки.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        no(
            "модуль в CommonModules другого модуля",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Глубокий\");\nМ.Открыть();",
        ),
        no(
            "фабрика в модуле менеджера",
            "М = Ext.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        MvCase {
            file: Some(MV_BARE_BRANCHES),
            ..no(
                "голая форма при неэкспортной второй сигнатуре",
                "М = ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
            )
        },
        no(
            "код в строке Области",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\n#Область Р М = ОбщегоНазначения.ОбщийМодуль(\"Печать\");\n#КонецОбласти\nМ.Открыть();",
        ),
        no(
            "аргумент внутри Области",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nПодменить(\n#Область А\nМ\n#КонецОбласти\n);\nМ.Открыть();",
        ),
        MvCase {
            file: Some("CommonModules/Common/Ext/Module.bsl"),
            ..no(
                "голая форма в другом написании",
                "М = ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
            )
        },
        MvCase {
            callee: "ГМ.Открыть",
            ..no(
                "глобальная переменная",
                "ГМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nГМ.Открыть();",
            )
        },
        no(
            "квалификатор переприсвоен",
            "ОбщегоНазначения = Обработки.Х.Создать();\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        no(
            "квалификатор объявлен в процедуре",
            "Перем ОбщегоНазначения;\nМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
        ),
        MvCase {
            module_var: Some("ОбщегоНазначения"),
            ..no(
                "квалификатор — переменная модуля",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
            )
        },
        MvCase {
            module_var: Some("М"),
            ..no("переменная модуля", "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();")
        },
        MvCase {
            twin: Some("М = ОбщегоНазначения.ОбщийМодуль(\"Печать\");\nМ.Открыть();"),
            ..no(
                "две процедуры с одним именем",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
            )
        },
        MvCase {
            twin: Some("М = ДругойОбъект();\nМ.Открыть();"),
            ..no(
                "вторая процедура без общего модуля",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
            )
        },
    ];
    let wrong = run_module_variable_cases(&cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn module_variable_incremental_matches_full_rebuild() {
    // Обе ветки пакетного инкремента: выгрузка Конфигуратора и раскладка EDT.
    // `Отчеты` и `отчеты` в двух конфигурациях: вызов `В` адреса не получает,
    // хотя в пачке только один из литералов.
    let seed = |conn: &rusqlite::Connection, paths: [&str; 5], with_calls| {
        let [files, common, caller, reports_a, reports_b] = paths;
        for module in [files, reports_a, reports_b] {
            let id = ensure_file(conn, module);
            set_func(conn, id, "Открыть", "() Экспорт");
        }
        let common = ensure_file(conn, common);
        set_func(conn, common, "ОбщийМодуль", "(Имя) Экспорт");
        let caller = ensure_file(conn, caller);
        if with_calls {
            set_func_body(
                conn,
                caller,
                "А",
                "()",
                &format!("Процедура А()\n{MV_ASSIGN}\nМ.Открыть();\nКонецПроцедуры"),
            );
            set_func_body(
                conn,
                caller,
                "Б",
                "()",
                "Процедура Б()\nМ.Открыть();\nКонецПроцедуры",
            );
            set_func_body(
                conn,
                caller,
                "В",
                "()",
                "Процедура В()\nМ = ОбщегоНазначения.ОбщийМодуль(\"Отчеты\");\nМ.Открыть();\nКонецПроцедуры",
            );
            set_calls(
                conn,
                caller,
                &[("А", "М.Открыть"), ("Б", "М.Открыть"), ("В", "М.Открыть")],
            );
        }
    };
    let cfg = [
        MV_FILES,
        MV_COMMON,
        "Documents/Заказ/Ext/ObjectModule.bsl",
        "cfgA/CommonModules/Отчеты/Ext/Module.bsl",
        "cfgB/CommonModules/отчеты/Ext/Module.bsl",
    ];
    let edt = [
        "src/CommonModules/Файлы/Module.bsl",
        "src/CommonModules/ОбщегоНазначения/Module.bsl",
        "src/Documents/Заказ/ObjectModule.bsl",
        "src/CommonModules/Отчеты/Module.bsl",
        "src2/CommonModules/отчеты/Module.bsl",
    ];
    for (paths, is_edt) in [(cfg, false), (edt, true)] {
        let tmp_t = TempDir::new().unwrap();
        let repo_t = tmp_t.path().join("repo");
        std::fs::create_dir(&repo_t).unwrap();
        let mut st_t = fresh_storage(&tmp_t);
        seed(st_t.conn(), paths, true);
        run_index_extras(&repo_t, &mut st_t).unwrap();

        // Сперва вызывающий модуль без процедур и полный пересбор, затем
        // процедуры с вызовами и батч-инкремент только по этому модулю.
        let tmp_i = TempDir::new().unwrap();
        let repo_i = tmp_i.path().join("repo");
        std::fs::create_dir(&repo_i).unwrap();
        let mut st_i = fresh_storage(&tmp_i);
        seed(st_i.conn(), paths, false);
        run_index_extras(&repo_i, &mut st_i).unwrap();
        seed(st_i.conn(), paths, true);
        let changed = [repo_i.join(paths[2])];
        if is_edt {
            run_incremental_extras_edt(&repo_i, &mut st_i, &changed, &[]).unwrap();
        } else {
            run_incremental_extras(&repo_i, &mut st_i, &changed, &[]).unwrap();
        }

        let truth = snapshot_direct_keys(st_t.conn());
        let target = format!("{}::Открыть", paths[0]);
        assert_eq!(
            truth,
            vec![(format!("{}::А", paths[2]), "М.Открыть".to_string(), target)],
            "в полном пересборе адрес есть, прочие вызовы отсеяны (EDT: {is_edt})"
        );
        assert_eq!(
            snapshot_direct_keys(st_i.conn()),
            truth,
            "граф с адресами после батч-инкремента != полному пересбору (EDT: {is_edt})"
        );
    }
}

/// Пути сценария правки вызываемой стороны: модуль `Файлы`, фабрика,
/// вызывающий, вызывающий в модуле формы и модуль объекта этой формы (без
/// адреса правила (е) его вызов берёт правило (д)), одноимённый модуль другой
/// конфигурации, модуль приложения.
struct CalleeSidePaths {
    files: &'static str,
    common: &'static str,
    caller: &'static str,
    form: &'static str,
    form_object: &'static str,
    twin: &'static str,
    app: &'static str,
}

/// Содержимое изменяемого файла сценария: `None` — файла нет.
type CalleeSideFile = fn(&rusqlite::Connection, &str);

fn callee_side_seed(
    conn: &rusqlite::Connection,
    p: &CalleeSidePaths,
    changed: &str,
    state: Option<CalleeSideFile>,
) {
    let defaults: [(&str, CalleeSideFile); 3] = [
        (p.files, |c, path| {
            set_func(c, ensure_file(c, path), "Открыть", "() Экспорт")
        }),
        (p.common, |c, path| {
            set_func(c, ensure_file(c, path), "ОбщийМодуль", "(Имя) Экспорт")
        }),
        (p.app, |c, path| {
            ensure_file(c, path);
        }),
    ];
    for (path, fill) in defaults {
        if path != changed {
            fill(conn, path);
        }
    }
    if let Some(fill) = state {
        fill(conn, changed);
    }
    set_func(
        conn,
        ensure_file(conn, p.form_object),
        "Открыть",
        "() Экспорт",
    );
    for path in [p.caller, p.form] {
        seed_callee_side_caller(conn, path);
    }
}

fn seed_callee_side_caller(conn: &rusqlite::Connection, path: &str) {
    let caller = ensure_file(conn, path);
    set_func_body(
        conn,
        caller,
        "А",
        "()",
        &format!("Процедура А()\n{MV_ASSIGN}\nМ.Открыть();\nОбщегоНазначения.ОбщийМодуль(\"Файлы\").Открыть();\nКонецПроцедуры"),
    );
    set_calls(
        conn,
        caller,
        &[
            ("А", "ОбщегоНазначения.ОбщийМодуль"),
            ("А", "М.Открыть"),
            ("А", r#"().ОбщегоНазначения.ОбщийМодуль("Файлы").Открыть"#),
        ],
    );
}

/// Перевести изменяемый файл в новое состояние на месте, как это сделал бы
/// базовый индексатор перед вызовом надстройки.
fn callee_side_apply(conn: &rusqlite::Connection, changed: &str, state: Option<CalleeSideFile>) {
    if let Ok(id) = conn.query_row(
        "SELECT id FROM files WHERE path = ?1",
        params![changed],
        |r| r.get::<_, i64>(0),
    ) {
        for table in ["functions", "calls", "variables"] {
            conn.execute(
                &format!("DELETE FROM {table} WHERE file_id = ?1"),
                params![id],
            )
            .unwrap();
        }
        conn.execute("DELETE FROM files WHERE id = ?1", params![id])
            .unwrap();
    }
    if let Some(fill) = state {
        fill(conn, changed);
    }
}

#[test]
fn module_variable_callee_side_edit_matches_full_rebuild() {
    // Правка только вызываемой стороны: пачка не содержит вызывающего файла,
    // но его ребро должно стать таким же, как при полном пересборе.
    let not_exported: CalleeSideFile = |c, path| set_func(c, ensure_file(c, path), "Открыть", "()");
    let exported: CalleeSideFile =
        |c, path| set_func(c, ensure_file(c, path), "Открыть", "() Экспорт");
    let other_export: CalleeSideFile =
        |c, path| set_func(c, ensure_file(c, path), "Прочее", "() Экспорт");
    let factory: CalleeSideFile =
        |c, path| set_func(c, ensure_file(c, path), "ОбщийМодуль", "(Имя) Экспорт");
    let factory_two: CalleeSideFile = |c, path| {
        set_func(
            c,
            ensure_file(c, path),
            "ОбщийМодуль",
            "(Имя, Режим) Экспорт",
        )
    };
    let app_empty: CalleeSideFile = |c, path| {
        ensure_file(c, path);
    };
    let app_global: CalleeSideFile = |c, path| {
        let id = ensure_file(c, path);
        c.execute(
            "INSERT INTO variables (file_id, name, value) VALUES (?1, 'М', 'Экспорт')",
            params![id],
        )
        .unwrap();
    };
    let app_shadow: CalleeSideFile = |c, path| {
        let id = ensure_file(c, path);
        c.execute(
            "INSERT INTO variables (file_id, name, value) VALUES (?1, 'ОбщегоНазначения', 'Экспорт')",
            params![id],
        )
        .unwrap();
    };
    let cfg = CalleeSidePaths {
        files: MV_FILES,
        common: MV_COMMON,
        caller: "Documents/Заказ/Ext/ObjectModule.bsl",
        form: "Documents/Счёт/Forms/Форма/Ext/Form/Module.bsl",
        form_object: "Documents/Счёт/Ext/ObjectModule.bsl",
        twin: "cfgB/CommonModules/Файлы/Ext/Module.bsl",
        app: "Ext/ManagedApplicationModule.bsl",
    };
    let edt = CalleeSidePaths {
        files: "src/CommonModules/Файлы/Module.bsl",
        common: "src/CommonModules/ОбщегоНазначения/Module.bsl",
        caller: "src/Documents/Заказ/ObjectModule.bsl",
        form: "src/Documents/Счёт/Forms/Форма/Module.bsl",
        form_object: "src/Documents/Счёт/ObjectModule.bsl",
        twin: "src2/CommonModules/Файлы/Module.bsl",
        app: "src/Configuration/ManagedApplicationModule.bsl",
    };
    for (p, is_edt) in [(&cfg, false), (&edt, true)] {
        let cases: [(&str, &str, Option<CalleeSideFile>, Option<CalleeSideFile>); 9] = [
            (
                "Экспорт добавлен",
                p.files,
                Some(not_exported),
                Some(exported),
            ),
            ("Экспорт снят", p.files, Some(exported), Some(not_exported)),
            (
                "у фабрики второй параметр",
                p.common,
                Some(factory),
                Some(factory_two),
            ),
            (
                "одноимённый модуль другой конфигурации",
                p.twin,
                None,
                Some(exported),
            ),
            (
                "у копии модуля появился тот же метод",
                p.twin,
                Some(other_export),
                Some(exported),
            ),
            (
                "у копии модуля метода не стало",
                p.twin,
                Some(exported),
                Some(other_export),
            ),
            (
                "глобальная переменная с именем переменной",
                p.app,
                Some(app_empty),
                Some(app_global),
            ),
            (
                "глобальная переменная с именем квалификатора",
                p.app,
                Some(app_empty),
                Some(app_shadow),
            ),
            ("модуль удалён", p.files, Some(exported), None),
        ];
        for (name, changed, before, after) in cases {
            let full = |state| {
                let tmp = TempDir::new().unwrap();
                let repo = tmp.path().join("repo");
                std::fs::create_dir(&repo).unwrap();
                let mut st = fresh_storage(&tmp);
                callee_side_seed(st.conn(), p, changed, state);
                run_index_extras(&repo, &mut st).unwrap();
                snapshot_direct_keys(st.conn())
            };
            let truth = full(after);
            assert_ne!(
                full(before),
                truth,
                "{name}: сценарий не меняет граф (EDT: {is_edt})"
            );

            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir(&repo).unwrap();
            let mut st = fresh_storage(&tmp);
            callee_side_seed(st.conn(), p, changed, before);
            run_index_extras(&repo, &mut st).unwrap();
            callee_side_apply(st.conn(), changed, after);
            let (changed_files, deleted_files) = match after {
                Some(_) => (vec![repo.join(changed)], vec![]),
                None => (vec![], vec![repo.join(changed)]),
            };
            if is_edt {
                run_incremental_extras_edt(&repo, &mut st, &changed_files, &deleted_files).unwrap();
            } else {
                run_incremental_extras(&repo, &mut st, &changed_files, &deleted_files).unwrap();
            }
            assert_eq!(
                snapshot_direct_keys(st.conn()),
                truth,
                "{name}: граф после пачки только с вызываемой стороной != полному пересбору (EDT: {is_edt})"
            );
        }
    }
}

#[test]
fn module_variable_dependents_only_when_dependency_changed() {
    // Пачка с модулем фабрики или приложения, где фабрика и глобальные
    // переменные прежние (правка комментария), зависимых не даёт; пачка с
    // целевым модулем даёт обе процедуры с его литералом.
    let p = CalleeSidePaths {
        files: MV_FILES,
        common: MV_COMMON,
        caller: "Documents/Заказ/Ext/ObjectModule.bsl",
        form: "Documents/Счёт/Forms/Форма/Ext/Form/Module.bsl",
        form_object: "Documents/Счёт/Ext/ObjectModule.bsl",
        twin: "cfgB/CommonModules/Файлы/Ext/Module.bsl",
        app: "Ext/ManagedApplicationModule.bsl",
    };
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    callee_side_seed(st.conn(), &p, "", None);
    run_index_extras(&repo, &mut st).unwrap();
    for unchanged in [p.common, p.app] {
        assert_eq!(
            module_variable_dependents(st.conn(), &[unchanged.to_string()], &HashSet::new())
                .unwrap(),
            Vec::<(String, String)>::new(),
            "{unchanged}: фабрика и глобальные переменные не менялись"
        );
    }
    let both = vec![
        (p.caller.to_string(), "А".to_string()),
        (p.form.to_string(), "А".to_string()),
    ];
    assert_eq!(
        module_variable_dependents(st.conn(), &[p.files.to_string()], &HashSet::new()).unwrap(),
        both
    );
    // Новая глобальная переменная задевает только процедуры, где результат
    // фабрики кладут в переменную с её именем.
    let app = ensure_file(st.conn(), p.app);
    for (global, expected) in [("Другая", Vec::new()), ("М", both)] {
        st.conn()
            .execute(
                "INSERT INTO variables (file_id, name, value) VALUES (?1, ?2, 'Экспорт')",
                params![app, global],
            )
            .unwrap();
        assert_eq!(
            module_variable_dependents(st.conn(), &[p.app.to_string()], &HashSet::new()).unwrap(),
            expected,
            "глобальная `{global}`"
        );
    }
    // Вызов фабрики, тело которого не разобрать (`*`), зависит от любого
    // общего модуля пачки.
    let unparsed = "Documents/Г/Ext/ObjectModule.bsl";
    let id = ensure_file(st.conn(), unparsed);
    set_func(st.conn(), id, "А", "()");
    set_calls(st.conn(), id, &[("А", "ОбщегоНазначения.ОбщийМодуль")]);
    module_variable_dependents(st.conn(), &[unparsed.to_string()], &HashSet::new()).unwrap();
    assert!(
        module_variable_dependents(st.conn(), &[p.files.to_string()], &HashSet::new())
            .unwrap()
            .contains(&(unparsed.to_string(), "А".to_string()))
    );
}

#[test]
fn expression_receivers_do_not_bind_to_local_or_form_methods() {
    use code_index_core::parser::{bsl::BslParser, LanguageParser};

    let storage = Storage::open_in_memory().unwrap();
    storage
        .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
        .unwrap();
    let conn = storage.conn();
    seed_module_variable_modules(conn);
    let source = r#"Процедура Вызовы()
    Запрос.Выполнить().Открыть();
    ОбщегоНазначения.ОбщийМодуль("Файлы").Открыть();
    Common.CommonModule("Files").Open();
    Файлы.Открыть();
    Открыть();
КонецПроцедуры

Процедура Подмена(ОбщегоНазначения)
    ОбщегоНазначения.ОбщийМодуль("Файлы").Открыть();
КонецПроцедуры"#;
    let parsed = BslParser::new().parse(source, TEST_FORM).unwrap();
    let form = ensure_file(conn, TEST_FORM);
    for f in parsed.functions {
        set_func_body(
            conn,
            form,
            &f.name,
            f.args.as_deref().unwrap_or("()"),
            &f.body,
        );
    }
    set_func(conn, form, "Открыть", "()");
    let calls: Vec<_> = parsed
        .calls
        .iter()
        .map(|c| (c.caller.as_str(), c.callee.as_str()))
        .collect();
    set_calls(conn, form, &calls);
    build_call_graph(conn).unwrap();
    let target = |caller: &str, callee: &str| -> Option<String> {
        conn.query_row(
            "SELECT callee_proc_key FROM proc_call_graph WHERE caller_proc_key = ?1 AND callee_proc_name = ?2",
            params![format!("{TEST_FORM}::{caller}"), callee],
            |r| r.get(0),
        ).unwrap_or_else(|error| panic!("{caller} → {callee}: {error}; indexed calls: {calls:?}"))
    };
    let factory = r#"().ОбщегоНазначения.ОбщийМодуль("Файлы").Открыть"#;
    assert_eq!(target("Вызовы", "().Открыть"), None);
    assert_eq!(
        target("Вызовы", factory),
        Some(format!("{MV_FILES}::Открыть"))
    );
    assert_eq!(target("Подмена", factory), None);
    assert_eq!(
        target("Вызовы", r#"().Common.CommonModule("Files").Open"#).as_deref(),
        Some("CommonModules/Files/Ext/Module.bsl::Open")
    );
    assert_eq!(
        target("Вызовы", "Файлы.Открыть"),
        Some(format!("{MV_FILES}::Открыть"))
    );
    assert_eq!(
        target("Вызовы", "Открыть"),
        Some(format!("{TEST_FORM}::Открыть"))
    );
}

#[test]
fn module_variable_bare_call_survives_removal_of_another_factory() {
    // Два модуля `Factory` из разных конфигураций: у одного фабрика с одним
    // параметром, у другого с двумя, поэтому квалификатора `Factory` нет, а
    // голая форма в первом модуле допустима. Удаление посторонней фабрики
    // оставляет набор квалификаторов пустым — адрес голой формы сохраняется и
    // в пачке, и в полном пересборе.
    for (factory, twin, files, external, is_edt) in [
        (
            "cfgA/CommonModules/Factory/Ext/Module.bsl",
            "cfgB/CommonModules/Factory/Ext/Module.bsl",
            "cfgA/CommonModules/Files/Ext/Module.bsl",
            "cfgA/CommonModules/ExternalFactory/Ext/Module.bsl",
            false,
        ),
        (
            "src/CommonModules/Factory/Module.bsl",
            "src2/CommonModules/Factory/Module.bsl",
            "src/CommonModules/Files/Module.bsl",
            "src/CommonModules/ExternalFactory/Module.bsl",
            true,
        ),
    ] {
        let seed = |conn: &rusqlite::Connection, with_external: bool| {
            let id = ensure_file(conn, factory);
            set_func(conn, id, "ОбщийМодуль", "(Имя) Экспорт");
            set_func_body(
                conn,
                id,
                "П",
                "()",
                "Процедура П()\nМ = ОбщийМодуль(\"Files\");\nМ.Открыть();\nКонецПроцедуры",
            );
            set_calls(conn, id, &[("П", "ОбщийМодуль"), ("П", "М.Открыть")]);
            set_func(
                conn,
                ensure_file(conn, twin),
                "ОбщийМодуль",
                "(Имя, Режим) Экспорт",
            );
            set_func(conn, ensure_file(conn, files), "Открыть", "() Экспорт");
            if with_external {
                set_func(
                    conn,
                    ensure_file(conn, external),
                    "ОбщийМодуль",
                    "(Имя) Экспорт",
                );
            }
        };
        let expected = vec![(
            format!("{factory}::П"),
            "М.Открыть".to_string(),
            format!("{files}::Открыть"),
        )];

        let tmp_t = TempDir::new().unwrap();
        let repo_t = tmp_t.path().join("repo");
        std::fs::create_dir(&repo_t).unwrap();
        let mut st_t = fresh_storage(&tmp_t);
        seed(st_t.conn(), false);
        run_index_extras(&repo_t, &mut st_t).unwrap();
        let address = |conn: &rusqlite::Connection| {
            snapshot_direct_keys(conn)
                .into_iter()
                .filter(|(_, callee, _)| callee == "М.Открыть")
                .collect::<Vec<_>>()
        };
        assert_eq!(
            address(st_t.conn()),
            expected,
            "полный пересбор (EDT: {is_edt})"
        );

        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let mut st = fresh_storage(&tmp);
        seed(st.conn(), true);
        run_index_extras(&repo, &mut st).unwrap();
        callee_side_apply(st.conn(), external, None);
        let deleted = [repo.join(external)];
        if is_edt {
            run_incremental_extras_edt(&repo, &mut st, &[], &deleted).unwrap();
        } else {
            run_incremental_extras(&repo, &mut st, &[], &deleted).unwrap();
        }
        assert_eq!(
            snapshot_direct_keys(st.conn()),
            snapshot_direct_keys(st_t.conn()),
            "пачка с удалённой посторонней фабрикой != полному пересбору (EDT: {is_edt})"
        );
    }
}

#[test]
fn module_variable_users_take_every_spelling() {
    // Полное построение берёт в справочник вызов фабрики в любом регистре
    // кириллицы и в английском написании.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    let callers = [
        (
            "Documents/А/Ext/ObjectModule.bsl",
            "ОбщегоНазначения.ОБЩИЙМОДУЛЬ",
        ),
        (
            "Documents/Б/Ext/ObjectModule.bsl",
            "ОбщегоНазначения.ОбщиЙМоДуЛь",
        ),
        ("Documents/В/Ext/ObjectModule.bsl", "Common.CommonModule"),
    ];
    for (path, factory) in callers {
        let id = ensure_file(st.conn(), path);
        set_func_body(
            st.conn(),
            id,
            "П",
            "()",
            &format!("Процедура П()\nМ = {factory}(\"Файлы\");\nМ.Открыть();\nКонецПроцедуры"),
        );
        set_calls(st.conn(), id, &[("П", factory), ("П", "М.Открыть")]);
    }
    run_index_extras(&repo, &mut st).unwrap();
    let rows: Vec<(String, String, String, String)> = st
        .conn()
        .prepare(
            "SELECT file, qualifier, literal, variable FROM module_variable_users ORDER BY file",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let row = |file: &str, qualifier: &str| {
        (
            file.to_string(),
            qualifier.to_string(),
            "файлы".to_string(),
            "м".to_string(),
        )
    };
    assert_eq!(
        rows,
        vec![
            row(callers[0].0, "общегоназначения"),
            row(callers[1].0, "общегоназначения"),
            row(callers[2].0, "common"),
        ]
    );
}

#[test]
fn module_variable_caller_then_callee_edit_matches_full_rebuild() {
    // Пачка вызывающего обновляет справочник вызовов фабрики, и следующая
    // пачка только с вызываемым модулем находит новую процедуру.
    let p = CalleeSidePaths {
        files: MV_FILES,
        common: MV_COMMON,
        caller: "Documents/Заказ/Ext/ObjectModule.bsl",
        form: "Documents/Счёт/Forms/Форма/Ext/Form/Module.bsl",
        form_object: "Documents/Счёт/Ext/ObjectModule.bsl",
        twin: "cfgB/CommonModules/Файлы/Ext/Module.bsl",
        app: "Ext/ManagedApplicationModule.bsl",
    };
    let not_exported: CalleeSideFile = |c, path| set_func(c, ensure_file(c, path), "Открыть", "()");
    let tmp_t = TempDir::new().unwrap();
    let repo_t = tmp_t.path().join("repo");
    std::fs::create_dir(&repo_t).unwrap();
    let mut st_t = fresh_storage(&tmp_t);
    callee_side_seed(st_t.conn(), &p, p.files, Some(not_exported));
    run_index_extras(&repo_t, &mut st_t).unwrap();

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    callee_side_seed(st.conn(), &p, "", None);
    let empty: CalleeSideFile = |c, path| {
        ensure_file(c, path);
    };
    for path in [p.caller, p.form] {
        callee_side_apply(st.conn(), path, Some(empty));
    }
    run_index_extras(&repo, &mut st).unwrap();
    for path in [p.caller, p.form] {
        callee_side_apply(st.conn(), path, Some(seed_callee_side_caller));
    }
    let callers = [repo.join(p.caller), repo.join(p.form)];
    run_incremental_extras(&repo, &mut st, &callers, &[]).unwrap();
    callee_side_apply(st.conn(), p.files, Some(not_exported));
    run_incremental_extras(&repo, &mut st, &[repo.join(p.files)], &[]).unwrap();
    assert_eq!(
        snapshot_direct_keys(st.conn()),
        snapshot_direct_keys(st_t.conn())
    );
}

#[test]
fn qualified_callers_variable_edges_keep_per_edge_order() {
    // Шаг 2 читает строки `calls` одним запросом на написание; ответ должен
    // совпасть с чтением по каждому ребру: та же очередь рёбер, у ребра — его
    // строки по возрастанию `id`, без строк одноимённой процедуры другого модуля.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    let body = format!("Процедура П()\n{MV_ASSIGN}\nМ.Открыть();\nМ.Открыть();\nКонецПроцедуры");
    {
        let conn = st.conn();
        seed_module_variable_modules(conn);
        for (i, doc) in ["Б", "А", "В", "Г"].iter().enumerate() {
            let id = ensure_file(conn, &format!("Documents/{doc}/Ext/ObjectModule.bsl"));
            // У `Г` присваивания нет: его вызовы адреса не получают.
            let text = if *doc == "Г" {
                "Процедура П()\nКонецПроцедуры"
            } else {
                &body
            };
            set_func_body(conn, id, "П", "()", text);
            set_func_body(conn, id, "Р", "()", &body);
            let calls = [
                ("П", "М.Открыть"),
                ("Р", "М.Открыть"),
                ("П", "М.Открыть"),
                ("Р", "М.Закрыть"),
            ];
            set_calls(conn, id, &calls[i % 2..]);
        }
    }
    run_index_extras(&repo, &mut st).unwrap();

    let conn = st.conn();
    let edges: Vec<(String, String)> = conn
        .prepare(
            "SELECT caller_proc_key, callee_proc_name FROM proc_call_graph \
             WHERE repo = ?1 AND call_type = 'direct' \
               AND callee_proc_key IN (SELECT path || '::' || name FROM exported_procs \
                                       WHERE repo = ?1 AND name = 'Открыть') \
               AND instr(callee_proc_name, '.') > 0",
        )
        .unwrap()
        .query_map(params![REPO_DEFAULT], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut want: Vec<i64> = Vec::new();
    for (key, callee) in &edges {
        let (path, caller) = key.split_once("::").unwrap();
        let ids = conn
            .prepare(
                "SELECT c.id FROM calls c JOIN files f ON f.id = c.file_id \
                 WHERE c.callee = ?1 AND c.caller = ?2 AND f.path = ?3",
            )
            .unwrap()
            .query_map(params![callee, caller, path], |r| r.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        want.extend(ids);
    }
    let got: Vec<i64> = crate::qualified_callers::qualified_callers(&st, "Открыть")
        .into_iter()
        .filter_map(|c| c.id)
        .collect();
    assert_eq!(want.len(), 9, "строки трёх модулей с присваиванием");
    assert_eq!(got, want);
}

#[test]
fn indexed_case_resolution_matches_full_for_unicode_and_ambiguity() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    write(&repo.join("Configuration.xml"), "<Configuration/>");
    let caller = "CommonModules/Caller/Ext/Module.bsl";
    let a = "CommonModules/First/Ext/Module.bsl";
    let b = "CommonModules/Second/Ext/Module.bsl";
    let make_storage = || {
        let storage = Storage::open_in_memory().unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        let conn = storage.conn();
        let caller = ensure_file(conn, caller);
        set_func(conn, caller, "Caller", "()");
        set_calls(
            conn,
            caller,
            &[
                ("Caller", "ключмодуля"),
                ("Caller", "keycase"),
                ("Caller", "i\u{307}sim"),
                ("Caller", "DUPLICATEKEY"),
            ],
        );
        let first = ensure_file(conn, a);
        for name in ["КлючМодуля", "KeyCase", "İsim", "DuplicateKey"] {
            set_func(conn, first, name, "() Экспорт");
        }
        set_func(conn, ensure_file(conn, b), "duplicatekey", "() Экспорт");
        storage
    };
    let mut full = make_storage();
    run_index_extras(repo, &mut full).unwrap();
    let mut batch = make_storage();
    run_incremental_extras(repo, &mut batch, &[repo.join(caller)], &[]).unwrap();
    let expected = snapshot_direct_keys(full.conn());
    assert_eq!(snapshot_direct_keys(batch.conn()), expected);
    for (name, target) in [
        ("ключмодуля", "КлючМодуля"),
        ("keycase", "KeyCase"),
        ("i\u{307}sim", "İsim"),
        ("DUPLICATEKEY", ""),
    ] {
        let edge = expected
            .iter()
            .find(|(_, callee, _)| callee == name)
            .unwrap();
        let address = if target.is_empty() {
            String::new()
        } else {
            format!("{a}::{target}")
        };
        assert_eq!(edge.2, address);
    }
}

fn storage_in_memory_for_graph() -> Storage {
    let storage = Storage::open_in_memory().unwrap();
    storage
        .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
        .unwrap();
    storage
}

#[test]
fn edt_shared_form_preserves_each_project_on_full_scan_and_watcher_updates() {
    use rusqlite::OptionalExtension;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    edt_stand(repo);
    edt_stand(&repo.join("extensions/Feature"));

    let relative = "src/Catalogs/Товары/Forms/ItemForm/Form.form";
    let extension_relative = format!("extensions/Feature/{relative}");
    let base_form = repo.join(relative);
    let extension_form = repo.join(&extension_relative);
    let extension_object = repo.join("extensions/Feature/src/Catalogs/Товары/Товары.mdo");
    let control = repo.join("src/Catalogs/Товары/Forms/Control/Form.form");
    let write_form = |path: &Path, handler: &str| {
        write(
            path,
            &format!(
                r#"<form:Form xmlns:form="http://g5.1c.ru/v8/dt/form">
                    <handlers><event>OnOpen</event><name>{handler}</name></handlers>
                </form:Form>"#
            ),
        );
    };
    write_form(&base_form, "SharedOpen");
    write_form(&extension_form, "SharedOpen");
    write_form(&control, "ControlOpen");
    let orphan = repo.join("other").join(relative);
    write_form(&orphan, "NotAnEdtProject");

    let mut storage = storage_in_memory_for_graph();
    let base_module = relative.replace("Form.form", "Module.bsl");
    let extension_module = extension_relative.replace("Form.form", "Module.bsl");
    for (module, handler) in [
        (base_module.as_str(), "SharedOpen"),
        (extension_module.as_str(), "SharedOpen"),
        (extension_module.as_str(), "EditedOpen"),
    ] {
        let id = ensure_file(storage.conn(), module);
        set_func(storage.conn(), id, handler, "()");
    }

    let handlers = |st: &Storage, name: &str| -> Vec<serde_json::Value> {
        let json: Option<String> = st
            .conn()
            .query_row(
                "SELECT handlers_json FROM metadata_forms WHERE owner_full_name = 'Catalogs.Товары' AND form_name = ?",
                [name],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        json.map(|json| serde_json::from_str(&json).unwrap())
            .unwrap_or_default()
    };
    let edges = |st: &Storage| -> Vec<Option<String>> {
        st.conn()
            .prepare(
                "SELECT callee_proc_key FROM proc_call_graph WHERE call_type = 'form_event'
                 AND caller_proc_key LIKE 'form::Catalogs.Товары::ItemForm::%' ORDER BY callee_proc_key",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let update = |st: &mut Storage, changed: &Path| {
        run_incremental_extras(repo, st, &[changed.to_path_buf()], &[]).unwrap()
    };
    let remove = |st: &mut Storage, deleted: &Path| {
        std::fs::remove_file(deleted).unwrap();
        run_incremental_extras(repo, st, &[], &[deleted.to_path_buf()]).unwrap();
    };

    run_index_extras(repo, &mut storage).unwrap();
    let full = handlers(&storage, "ItemForm");
    let full_edges = edges(&storage);
    let control_before = handlers(&storage, "Control");
    write_form(&extension_form, "EditedOpen");
    update(&mut storage, &extension_form);
    update(&mut storage, &orphan);
    let edited = handlers(&storage, "ItemForm");
    let edited_edges = edges(&storage);
    remove(&mut storage, &extension_form);
    let after_form_removed = handlers(&storage, "ItemForm");
    let after_form_removed_edges = edges(&storage);
    write_form(&extension_form, "EditedOpen");
    update(&mut storage, &extension_form);
    let object_xml = std::fs::read_to_string(&extension_object).unwrap();
    remove(&mut storage, &extension_object);
    let after_object_removed = handlers(&storage, "ItemForm");
    write(&extension_object, &object_xml);
    update(&mut storage, &extension_object);
    let after_object_restored = handlers(&storage, "ItemForm");
    remove(&mut storage, &base_form);
    let after_base_removed = handlers(&storage, "ItemForm");
    let last_edges = edges(&storage);
    remove(&mut storage, &extension_form);

    let graph_keys = |extension_handler: &str| {
        vec![
            Some(format!("{extension_module}::{extension_handler}")),
            Some(format!("{base_module}::SharedOpen")),
        ]
    };
    assert_eq!(
        (
            full.len(),
            edited.len(),
            after_form_removed.len(),
            after_object_removed.len()
        ),
        (2, 2, 1, 1),
        "handler counts after full scan, edit, form deletion and object deletion"
    );
    assert!(full
        .iter()
        .any(|handler| handler["source_path"] == relative));
    assert!(full
        .iter()
        .any(|handler| handler["source_path"] == extension_relative));
    assert_eq!(full_edges, graph_keys("SharedOpen"));
    assert_eq!(edited_edges, graph_keys("EditedOpen"));
    assert_eq!(after_form_removed[0]["handler"], "SharedOpen");
    assert_eq!(
        after_form_removed_edges,
        [Some(format!("{base_module}::SharedOpen"))]
    );
    assert_eq!(after_object_removed, after_form_removed);
    assert_eq!(after_object_restored, edited);
    assert_eq!(after_base_removed.len(), 1);
    assert_eq!(after_base_removed[0]["source_path"], extension_relative);
    assert_eq!(
        last_edges,
        [Some(format!("{extension_module}::EditedOpen"))]
    );
    assert!(handlers(&storage, "ItemForm").is_empty());
    assert!(edges(&storage).is_empty());
    assert_eq!(control_before.len(), 1);
    assert!(control_before[0].get("source_path").is_none());
    assert_eq!(handlers(&storage, "Control"), control_before);

    // Маркер проекта может прийти позже формы или исчезнуть раньше неё.
    let marker = repo.join("extensions/Feature/src/Configuration/Configuration.mdo");
    let marker_xml = std::fs::read_to_string(&marker).unwrap();
    remove(&mut storage, &marker);
    write_form(&base_form, "SharedOpen");
    write_form(&extension_form, "EditedOpen");
    update(&mut storage, &base_form);
    update(&mut storage, &extension_form);
    assert_eq!(handlers(&storage, "ItemForm"), after_form_removed);
    write(&marker, &marker_xml);
    update(&mut storage, &marker);
    assert_eq!(handlers(&storage, "ItemForm"), edited);
    assert_eq!(edges(&storage), edited_edges);
    run_index_extras(repo, &mut storage).unwrap();
    assert_eq!(handlers(&storage, "ItemForm"), edited);
    assert_eq!(edges(&storage), edited_edges);
}

#[test]
fn issue_70_direct_callers_follow_export_changes_in_both_layouts() {
    for (edt, common, manager, control) in [
        (
            false,
            "CommonModules/Mod1/Ext/Module.bsl",
            "Catalogs/Cat/Ext/ManagerModule.bsl",
            "CommonModules/Control/Ext/Module.bsl",
        ),
        (
            true,
            "src/CommonModules/Mod1/Module.bsl",
            "src/Catalogs/Cat/ManagerModule.bsl",
            "src/CommonModules/Control/Module.bsl",
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path();
        if edt {
            edt_stand(repo);
        } else {
            write(&repo.join("Configuration.xml"), "<Configuration/>");
        }
        let caller = if edt {
            "src/CommonModules/Caller/Module.bsl"
        } else {
            "CommonModules/Caller/Ext/Module.bsl"
        };
        let init = |conn: &rusqlite::Connection| {
            let id = ensure_file(conn, caller);
            set_func(conn, id, "Caller", "()");
            set_calls(
                conn,
                id,
                &[
                    ("Caller", "Mod1.Foo"),
                    ("Caller", "mOD1.Foo"),
                    ("Caller", "Справочники.Cat.Bar"),
                    ("Caller", "Catalogs.Cat.Bar"),
                    ("Caller", "Control.Keep"),
                ],
            );
            set_func(conn, ensure_file(conn, control), "Keep", "() Экспорт");
        };
        let export_common: CalleeSideFile =
            |c, p| set_func(c, ensure_file(c, p), "Foo", "() Экспорт");
        let export_manager: CalleeSideFile =
            |c, p| set_func(c, ensure_file(c, p), "Bar", "() Экспорт");
        let no_export_common: CalleeSideFile = |c, p| set_func(c, ensure_file(c, p), "Foo", "()");
        let no_export_manager: CalleeSideFile = |c, p| set_func(c, ensure_file(c, p), "Bar", "()");
        let renamed_common: CalleeSideFile =
            |c, p| set_func(c, ensure_file(c, p), "NewFoo", "() Экспорт");
        let edited_body: CalleeSideFile =
            |c, p| set_func_body(c, ensure_file(c, p), "Foo", "() Экспорт", "Возврат 2;");
        let mut current = storage_in_memory_for_graph();
        init(current.conn());
        export_common(current.conn(), common);
        export_manager(current.conn(), manager);
        run_index_extras(repo, &mut current).unwrap();
        let bound = |storage: &Storage| {
            snapshot_direct_keys(storage.conn())
                .iter()
                .filter(|(_, _, key)| !key.is_empty())
                .count()
        };
        assert_eq!(bound(&current), 5);

        for (next_common, next_manager, expected_bound) in [
            (Some(edited_body), Some(export_manager), 5),
            (Some(no_export_common), Some(no_export_manager), 1),
            (Some(export_common), Some(export_manager), 5),
            (Some(renamed_common), None, 1),
            (Some(export_common), Some(export_manager), 5),
            (None, None, 1),
        ] {
            let mut changed = Vec::new();
            let mut deleted = Vec::new();
            let mut full = storage_in_memory_for_graph();
            init(full.conn());
            for (path, state) in [(common, next_common), (manager, next_manager)] {
                callee_side_apply(current.conn(), path, state);
                if let Some(fill) = state {
                    fill(full.conn(), path);
                    changed.push(repo.join(path));
                } else {
                    deleted.push(repo.join(path));
                }
            }
            run_incremental_extras(repo, &mut current, &changed, &deleted).unwrap();
            run_index_extras(repo, &mut full).unwrap();
            assert_eq!(bound(&full), expected_bound);
            assert_eq!(
                snapshot_direct_keys(current.conn()),
                snapshot_direct_keys(full.conn()),
                "EDT={edt}"
            );
            assert_eq!(
                snapshot_pcg(current.conn()),
                snapshot_pcg(full.conn()),
                "EDT={edt}"
            );
        }
    }
}

#[test]
fn issue_71_reserved_names_in_designer_paths() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("Forms").join("base");
    write(&repo.join("Configuration.xml"), "<Configuration/>");
    for (path, xml, kind, owner) in [
        (
            "CommonModules/Forms/Ext/Module.bsl",
            "CommonModules/Forms.xml",
            "Module",
            "CommonModules.Forms",
        ),
        (
            "HTTPServices/CommonForms/Ext/Module.bsl",
            "HTTPServices/CommonForms.xml",
            "Module",
            "HTTPServices.CommonForms",
        ),
        (
            "Bots/Forms/Ext/Module.bsl",
            "Bots/Forms.xml",
            "Module",
            "Bots.Forms",
        ),
        (
            "IntegrationServices/CommonForms/Ext/Module.bsl",
            "IntegrationServices/CommonForms.xml",
            "Module",
            "IntegrationServices.CommonForms",
        ),
        (
            "CommonForms/Forms/Ext/Form/Module.bsl",
            "CommonForms/Forms.xml",
            "FormModule",
            "CommonForms.Forms",
        ),
        (
            "Catalogs/Ext/Ext/ObjectModule.bsl",
            "Catalogs/Ext.xml",
            "ObjectModule",
            "Catalogs.Ext",
        ),
    ] {
        let path = repo.join(path);
        let xml = repo.join(xml);
        write(&xml, "<MetaDataObject/>");
        let raw_type = if kind == "FormModule" { "Module" } else { kind };
        let (actual, _) = modules::classify_module(&path, raw_type);
        assert_eq!(actual, kind, "{path:?}");
        let (actual_xml, actual_owner) = if kind == "FormModule" {
            find_form_owner(&path)
        } else {
            find_object_owner(&path)
        }
        .unwrap();
        assert_eq!((actual_xml, actual_owner), (xml, owner.to_owned()));
    }
    // Та же выгрузка Конфигуратора внутри `src/<каталог>` репозитория.
    let nested = tmp.path().join("proj").join("src").join("cf");
    write(&nested.join("Configuration.xml"), "<Configuration/>");
    for kind in [
        "CommonModules",
        "HTTPServices",
        "WebServices",
        "IntegrationServices",
        "Bots",
    ] {
        let path = nested.join(format!("{kind}/Forms/Ext/Module.bsl"));
        let xml = nested.join(format!("{kind}/Forms.xml"));
        write(&xml, "<MetaDataObject/>");
        assert_eq!(
            modules::classify_module(&path, "Module").0,
            "Module",
            "{path:?}"
        );
        assert_eq!(
            find_object_owner(&path).unwrap(),
            (xml, format!("{kind}.Forms"))
        );
    }
    for object in ["Forms", "CommonForms", "CommonModules"] {
        let dir = format!("Catalogs/{object}/Forms/Forms");
        assert_eq!(
            decode_form_path(&repo, &repo.join(&dir).join("Ext/Form.xml")),
            Some((format!("Catalogs.{object}"), "Forms".to_owned()))
        );
        assert_eq!(
            form_owner_object_module_candidates(&format!("{dir}/Ext/Form/Module.bsl")),
            [format!("Catalogs/{object}/Ext/ObjectModule.bsl")]
        );
        assert_eq!(
            exported::classify_module(&format!("{dir}/Ext/Form/Module.bsl")).0,
            "other"
        );
    }
    assert_eq!(
        decode_form_path(&repo, &repo.join("Catalogs/CommonForms/Forms/Ext/Form.xml")),
        Some(("Catalogs.CommonForms".into(), "Ext".into()))
    );
    assert_eq!(
        decode_form_path(&repo, &repo.join("CommonForms/CommonForms/Ext/Form.xml")),
        Some(("CommonForms.CommonForms".into(), "CommonForms".into()))
    );
    let control = repo.join("CommonCommands/Commands.xml");
    write(&control, "<MetaDataObject/>");
    assert!(
        find_object_command_owner(&repo.join("CommonCommands/Commands/Ext/CommandModule.bsl"))
            .is_none()
    );
    assert_eq!(
        exported::classify_module("src/Catalogs/Ext/ManagerModule.bsl"),
        ("manager", Some("Ext".into()), Some("Catalogs".into()))
    );
    assert_eq!(
        common_module_name("base/CommonModules/CommonModules/Ext/Module.bsl"),
        Some("CommonModules")
    );
    assert_eq!(
        common_module_name("src/CommonModules/Ext/Module.bsl"),
        Some("Ext")
    );
}

#[test]
fn issue_71_edt_modules_and_forms_ignore_project_parent_names() {
    let tmp = TempDir::new().unwrap();
    for parent in ["plain", "Forms", "Commands"] {
        let repo = tmp.path().join(parent).join("proj");
        edt_stand(&repo);
        let common = repo.join("src/CommonForms/Forms");
        let catalog = repo.join("src/Catalogs/Forms");
        write(
            &common.join("Forms.mdo"),
            r#"<CommonForm uuid="common"><name>Forms</name></CommonForm>"#,
        );
        write(
            &catalog.join("Forms.mdo"),
            r#"<Catalog uuid="object"><name>Forms</name><forms uuid="nested"><name>Forms</name></forms><commands uuid="command"><name>Commands</name></commands></Catalog>"#,
        );
        let paths = [
            (common.join("Module.bsl"), "CommonForms.Forms.FormModule"),
            (
                catalog.join("ManagerModule.bsl"),
                "Catalogs.Forms.ManagerModule",
            ),
            (
                catalog.join("Forms/Forms/Module.bsl"),
                "Catalogs.Forms.Form.Forms.FormModule",
            ),
            (
                catalog.join("Commands/Commands/CommandModule.bsl"),
                "Catalogs.Forms.Command.Commands.CommandModule",
            ),
        ];
        for (path, _) in &paths {
            write(path, "Процедура П()\nКонецПроцедуры");
        }
        let form_files = [
            common.join("Form.form"),
            catalog.join("Forms/Forms/Form.form"),
        ];
        for path in &form_files {
            write(path, "<Form/>");
        }
        let mut full = storage_in_memory_for_graph();
        run_index_extras(&repo, &mut full).unwrap();
        for (path, want) in paths {
            let actual: String = full
                .conn()
                .query_row(
                    "SELECT full_name FROM metadata_modules WHERE code_path = ?1",
                    [rel_path(&repo, &path)],
                    |row| row.get(0),
                )
                .unwrap_or_else(|e| panic!("{path:?}: {e}"));
            assert_eq!(actual, want);
        }
        let mut incremental = storage_in_memory_for_graph();
        run_incremental_extras(&repo, &mut incremental, &form_files, &[]).unwrap();
        let matching_forms = |storage: &Storage| {
            let mut stmt = storage.conn().prepare(
                "SELECT owner_full_name, form_name FROM metadata_forms WHERE form_name = 'Forms' ORDER BY owner_full_name"
            ).unwrap();
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert_eq!(
            matching_forms(&full),
            [
                ("Catalogs.Forms".into(), "Forms".into()),
                ("CommonForms.Forms".into(), "Forms".into())
            ]
        );
        assert_eq!(matching_forms(&incremental), matching_forms(&full));
    }
}

/// Модули менеджера фикстуры: процедура `Открыть` экспортная у каждого.
const MV_MANAGERS: [&str; 7] = [
    "Catalogs/Организации/Ext/ManagerModule.bsl",
    "Catalogs/Organizations/Ext/ManagerModule.bsl",
    "InformationRegisters/Курсы/Ext/ManagerModule.bsl",
    "src/Documents/Заказ/ManagerModule.bsl",
    "Enums/Виды/Ext/ManagerModule.bsl",
    "Catalogs/Двойной/Ext/ManagerModule.bsl",
    "ext/Catalogs/Двойной/Ext/ManagerModule.bsl",
];

/// `М.Открыть` с адресом в модуле менеджера `path`.
const fn manager(id: &'static str, body: &'static str, path: &'static str) -> MvCase {
    MvCase {
        expect: Some(path),
        ..yes(id, body)
    }
}

#[test]
fn manager_variable_calls_get_address() {
    let cases = [
        manager(
            "справочник",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\");\nМ.Открыть();",
            "Catalogs/Организации/Ext/ManagerModule.bsl::Открыть",
        ),
        manager(
            "регистр букв",
            "М = ОбщегоНазначения.ОбщийМодуль(\"справочники.ОРГАНИЗАЦИИ\");\nМ.Открыть();",
            "Catalogs/Организации/Ext/ManagerModule.bsl::Открыть",
        ),
        manager(
            "английская фабрика",
            "М = Common.CommonModule(\"Catalogs.Organizations\");\nМ.Открыть();",
            "Catalogs/Organizations/Ext/ManagerModule.bsl::Открыть",
        ),
        manager(
            "регистр сведений",
            "М = ОбщегоНазначения.ОбщийМодуль(\"РегистрыСведений.Курсы\");\nМ.Открыть();",
            "InformationRegisters/Курсы/Ext/ManagerModule.bsl::Открыть",
        ),
        manager(
            "раскладка EDT",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Документы.Заказ\");\nМ.Открыть();",
            "src/Documents/Заказ/ManagerModule.bsl::Открыть",
        ),
        // Метод экспортируют два модуля менеджера объекта (две конфигурации или
        // расширение): какой вызывается, не понять, — как с общим модулем.
        no(
            "два модуля объекта",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Двойной\");\nМ.Открыть();",
        ),
        // Объект с этим именем есть, но другого вида.
        no(
            "чужой вид",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Курсы\");\nМ.Открыть();",
        ),
        // БСП бросает исключение: вид на другом языке, не из списка, лишняя
        // часть имени, объекта нет.
        no(
            "английский вид у русской фабрики",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Catalogs.Организации\");\nМ.Открыть();",
        ),
        no(
            "русский вид у английской фабрики",
            "М = Common.CommonModule(\"Справочники.Organizations\");\nМ.Открыть();",
        ),
        no(
            "перечисление",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Перечисления.Виды\");\nМ.Открыть();",
        ),
        no(
            "три части",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации.Открыть\");\nМ.Открыть();",
        ),
        no(
            "пустое имя объекта",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.\");\nМ.Открыть();",
        ),
        no(
            "объекта нет",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Нет\");\nМ.Открыть();",
        ),
        no(
            "два разных объекта",
            "Если Истина Тогда\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\");\nИначе\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"РегистрыСведений.Курсы\");\nКонецЕсли;\nМ.Открыть();",
        ),
        no(
            "общий модуль и менеджер",
            "Если Истина Тогда\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nИначе\n\tМ = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\");\nКонецЕсли;\nМ.Открыть();",
        ),
        // Вызов без переменной: получатель — сама фабрика.
        MvCase {
            callee: "().ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\").Открыть",
            ..manager(
                "прямой вызов",
                "ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\").Открыть();",
                "Catalogs/Организации/Ext/ManagerModule.bsl::Открыть",
            )
        },
        MvCase {
            callee: "().Common.CommonModule(\"Catalogs.Organizations\").Открыть",
            ..manager(
                "прямой вызов, английская фабрика",
                "Common.CommonModule(\"Catalogs.Organizations\").Открыть();",
                "Catalogs/Organizations/Ext/ManagerModule.bsl::Открыть",
            )
        },
        MvCase {
            callee: "().ОбщегоНазначения.ОбщийМодуль(\"Справочники.Двойной\").Открыть",
            ..no(
                "прямой вызов, два модуля объекта",
                "ОбщегоНазначения.ОбщийМодуль(\"Справочники.Двойной\").Открыть();",
            )
        },
        MvCase {
            callee: "().ОбщегоНазначения.ОбщийМодуль(\"Catalogs.Организации\").Открыть",
            ..no(
                "прямой вызов, вид на чужом языке",
                "ОбщегоНазначения.ОбщийМодуль(\"Catalogs.Организации\").Открыть();",
            )
        },
    ];
    let wrong = run_module_variable_cases_with(&MV_MANAGERS, &cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
    // Имя прямого вызова в случаях выше — то, что пишет разбор BSL.
    use code_index_core::parser::{bsl::BslParser, LanguageParser};
    let parsed = BslParser::new()
        .parse(
            "Процедура П()\n\tОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\").Открыть();\nКонецПроцедуры",
            TEST_FORM,
        )
        .unwrap();
    let direct = cases
        .iter()
        .find(|c| c.id == "прямой вызов")
        .unwrap()
        .callee;
    assert!(
        parsed.calls.iter().any(|c| c.callee == direct),
        "{:?}",
        parsed.calls.iter().map(|c| &c.callee).collect::<Vec<_>>()
    );
}

/// Модуль менеджера по `"Вид.Имя"` отдаёт только фабрика с веткой
/// `СерверныйМодульМенеджера`: серверная — да, клиентская
/// `ОбщегоНазначенияКлиент.ОбщийМодуль` — нет, через переменную и прямым вызовом,
/// на обоих языках. Обычное имя общего модуля обе фабрики адресуют, как и раньше.
#[test]
fn manager_literal_only_from_factory_with_manager_branch() {
    const ORGANIZATIONS: &str = "Catalogs/Организации/Ext/ManagerModule.bsl::Открыть";
    const ORGANIZATIONS_EN: &str = "Catalogs/Organizations/Ext/ManagerModule.bsl::Открыть";
    const FILES: &str = "CommonModules/Файлы/Ext/Module.bsl::Открыть";
    let direct = |callee: &'static str, case: MvCase| MvCase { callee, ..case };
    let cases = [
        manager(
            "сервер, переменная, менеджер",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\");\nМ.Открыть();",
            ORGANIZATIONS,
        ),
        direct(
            "().ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\").Открыть",
            manager(
                "сервер, прямой, менеджер",
                "ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\").Открыть();",
                ORGANIZATIONS,
            ),
        ),
        no(
            "клиент, переменная, менеджер",
            "М = ОбщегоНазначенияКлиент.ОбщийМодуль(\"Справочники.Организации\");\nМ.Открыть();",
        ),
        direct(
            "().ОбщегоНазначенияКлиент.ОбщийМодуль(\"Справочники.Организации\").Открыть",
            no(
                "клиент, прямой, менеджер",
                "ОбщегоНазначенияКлиент.ОбщийМодуль(\"Справочники.Организации\").Открыть();",
            ),
        ),
        manager(
            "сервер, переменная, общий модуль",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
            FILES,
        ),
        direct(
            "().ОбщегоНазначения.ОбщийМодуль(\"Файлы\").Открыть",
            manager(
                "сервер, прямой, общий модуль",
                "ОбщегоНазначения.ОбщийМодуль(\"Файлы\").Открыть();",
                FILES,
            ),
        ),
        manager(
            "клиент, переменная, общий модуль",
            "М = ОбщегоНазначенияКлиент.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
            FILES,
        ),
        direct(
            "().ОбщегоНазначенияКлиент.ОбщийМодуль(\"Файлы\").Открыть",
            manager(
                "клиент, прямой, общий модуль",
                "ОбщегоНазначенияКлиент.ОбщийМодуль(\"Файлы\").Открыть();",
                FILES,
            ),
        ),
        manager(
            "английский сервер, переменная, менеджер",
            "М = Common.CommonModule(\"Catalogs.Organizations\");\nМ.Открыть();",
            ORGANIZATIONS_EN,
        ),
        no(
            "английский клиент, переменная, менеджер",
            "М = CommonClient.CommonModule(\"Catalogs.Organizations\");\nМ.Открыть();",
        ),
        direct(
            "().CommonClient.CommonModule(\"Catalogs.Organizations\").Открыть",
            no(
                "английский клиент, прямой, менеджер",
                "CommonClient.CommonModule(\"Catalogs.Organizations\").Открыть();",
            ),
        ),
        manager(
            "английский клиент, переменная, общий модуль",
            "М = CommonClient.CommonModule(\"Файлы\");\nМ.Открыть();",
            FILES,
        ),
        // Голая форма в модуле самой фабрики.
        MvCase {
            file: Some(MV_COMMON),
            ..manager(
                "голая форма в серверной фабрике",
                "М = ОбщийМодуль(\"Справочники.Организации\");\nМ.Открыть();",
                ORGANIZATIONS,
            )
        },
        MvCase {
            file: Some(MV_CLIENT),
            ..no(
                "голая форма в клиентской фабрике",
                "М = ОбщийМодуль(\"Справочники.Организации\");\nМ.Открыть();",
            )
        },
        // Ветка не подтверждена: имя только в комментарии и строке; ветка у
        // одной из двух функций под `#Если` или у одной из одноимённых фабрик.
        no(
            "ветка в комментарии и строке",
            "М = ВеткаВТексте.ОбщийМодуль(\"Справочники.Организации\");\nМ.Открыть();",
        ),
        no(
            "ветка у одной из двух функций",
            "М = ВеткаВОднойИзДвух.ОбщийМодуль(\"Справочники.Организации\");\nМ.Открыть();",
        ),
        no(
            "ветка у одной из одноимённых фабрик",
            "М = Фабрика3.ОбщийМодуль(\"Справочники.Организации\");\nМ.Открыть();",
        ),
        no(
            "ветка у одной из одноимённых фабрик, другой порядок",
            "М = Фабрика4.ОбщийМодуль(\"Справочники.Организации\");\nМ.Открыть();",
        ),
        no(
            "ветка под #Если",
            "М = ВеткаПодЕсли.ОбщийМодуль(\"Справочники.Организации\");
М.Открыть();",
        ),
        manager(
            "ветка под #Если, общий модуль",
            "М = ВеткаПодЕсли.ОбщийМодуль(\"Файлы\");
М.Открыть();",
            FILES,
        ),
        manager(
            "ветка внутри #Область",
            "М = ВеткаВОбласти.ОбщийМодуль(\"Справочники.Организации\");
М.Открыть();",
            ORGANIZATIONS,
        ),
        no(
            "имя ветки только в имени области",
            "М = ВеткаИменемОбласти.ОбщийМодуль(\"Справочники.Организации\");
М.Открыть();",
        ),
        no(
            "имя ветки у параметра, без вызова",
            "М = ВеткаИменемПараметра.ОбщийМодуль(\"Справочники.Организации\");
М.Открыть();",
        ),
        no(
            "имя ветки у переменной, без вызова",
            "М = ВеткаИменемПеременной.ОбщийМодуль(\"Справочники.Организации\");
М.Открыть();",
        ),
        manager(
            "ветка у одной из двух функций, общий модуль",
            "М = ВеткаВОднойИзДвух.ОбщийМодуль(\"Файлы\");\nМ.Открыть();",
            FILES,
        ),
    ];
    let wrong = run_module_variable_cases_with(&MV_MANAGERS, &cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
    // Имена прямых вызовов выше — те, что пишет разбор BSL.
    use code_index_core::parser::{bsl::BslParser, LanguageParser};
    for c in cases.iter().filter(|c| c.callee.starts_with("().")) {
        let parsed = BslParser::new()
            .parse(
                &format!("Процедура П()\n\t{}\nКонецПроцедуры", c.body),
                TEST_FORM,
            )
            .unwrap();
        assert!(
            parsed.calls.iter().any(|call| call.callee == c.callee),
            "{}: {:?}",
            c.id,
            parsed
                .calls
                .iter()
                .map(|call| &call.callee)
                .collect::<Vec<_>>()
        );
    }
}

/// Сброс рёбер зависимых процедур в пачке не зависит от индекса
/// `idx_def_source`: полный пересбор графа снимает его на время работы, и при
/// обрыве пересбора индекса нет до следующего открытия базы. Запрос с
/// подсказкой `INDEXED BY` без индекса падал бы.
#[test]
fn reset_dependent_edges_without_def_source_index() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    let caller = "Documents/Заказ/Ext/ObjectModule.bsl";
    {
        let conn = st.conn();
        seed_module_variable_modules(conn);
        let id = ensure_file(conn, caller);
        set_func_body(
            conn,
            id,
            "П",
            "()",
            &format!(
                "Процедура П()
{MV_ASSIGN}
М.Открыть();
КонецПроцедуры"
            ),
        );
        set_calls(
            conn,
            id,
            &[("П", "ОбщегоНазначения.ОбщийМодуль"), ("П", "М.Открыть")],
        );
    }
    run_index_extras(&repo, &mut st).unwrap();
    let before = snapshot_direct_keys(st.conn());
    let conn = st.conn();
    conn.execute_batch("DROP INDEX idx_def_source;").unwrap();
    call_graph::reset_direct_edges_of_callers(conn, &[(caller.to_string(), "П".to_string())])
        .unwrap();
    let edges: Vec<String> = conn
        .prepare(
            "SELECT callee_proc_name FROM proc_call_graph \
             WHERE caller_proc_key = ?1 AND call_type = 'direct' ORDER BY 1",
        )
        .unwrap()
        .query_map(params![format!("{caller}::П")], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        edges,
        vec![
            "М.Открыть".to_string(),
            "ОбщегоНазначения.ОбщийМодуль".to_string()
        ]
    );
    assert!(!before.is_empty());
}

/// Сброс рёбер зависимых берёт их по файлу (`idx_def_source`) и со статистикой
/// `ANALYZE`, и без неё; без индекса запрос строится без подсказки.
#[test]
fn reset_dependent_edges_plan_uses_def_source_index() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    {
        let conn = st.conn();
        seed_module_variable_modules(conn);
        let id = ensure_file(conn, "Documents/Заказ/Ext/ObjectModule.bsl");
        set_calls(conn, id, &[("П", "Открыть"), ("П", "Закрыть")]);
    }
    run_index_extras(&repo, &mut st).unwrap();
    let conn = st.conn();
    let plan = |conn: &rusqlite::Connection| -> String {
        let sql = call_graph::reset_edges_sql(conn).unwrap();
        conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params![REPO_DEFAULT, "k", "f", "c"], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("; ")
    };
    conn.execute_batch("ANALYZE;").unwrap();
    assert!(
        plan(conn).contains("idx_def_source"),
        "со статистикой: {}",
        plan(conn)
    );
    conn.execute_batch("DELETE FROM sqlite_stat1; ANALYZE sqlite_master;")
        .unwrap();
    assert!(
        plan(conn).contains("idx_def_source"),
        "без статистики: {}",
        plan(conn)
    );
    conn.execute_batch("DROP INDEX idx_def_source;").unwrap();
    assert!(
        !plan(conn).contains("idx_def_source"),
        "без индекса: {}",
        plan(conn)
    );
}

/// Все 16 видов, которые принимает `СерверныйМодульМенеджера` БСП: русское имя
/// коллекции у `ОбщийМодуль`, английское у `CommonModule`, папка выгрузки —
/// английское имя. Отдельный список, а не `MANAGER_FOLDERS` с общей таблицей видов:
/// перепутанная пара или опечатка в них даёт здесь неверный адрес или его отсутствие.
#[test]
fn manager_variable_every_kind_on_both_languages() {
    const KINDS: [(&str, &str); 16] = [
        ("Константы", "Constants"),
        ("РегистрыСведений", "InformationRegisters"),
        ("РегистрыНакопления", "AccumulationRegisters"),
        ("РегистрыБухгалтерии", "AccountingRegisters"),
        ("РегистрыРасчета", "CalculationRegisters"),
        ("Справочники", "Catalogs"),
        ("Документы", "Documents"),
        ("Отчеты", "Reports"),
        ("Обработки", "DataProcessors"),
        ("БизнесПроцессы", "BusinessProcesses"),
        ("ЖурналыДокументов", "DocumentJournals"),
        ("Задачи", "Tasks"),
        ("ПланыСчетов", "ChartsOfAccounts"),
        ("ПланыОбмена", "ExchangePlans"),
        ("ПланыВидовХарактеристик", "ChartsOfCharacteristicTypes"),
        ("ПланыВидовРасчета", "ChartsOfCalculationTypes"),
    ];
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
    let mut modules = Vec::new();
    let mut cases = Vec::new();
    for (ru, en) in KINDS {
        let path = leak(format!("{en}/Объект{en}/Ext/ManagerModule.bsl"));
        modules.push(path);
        let target = leak(format!("{path}::Открыть"));
        cases.push(manager(
            leak(format!("{en} рус")),
            leak(format!(
                "М = ОбщегоНазначения.ОбщийМодуль(\"{ru}.Объект{en}\");\nМ.Открыть();"
            )),
            target,
        ));
        cases.push(manager(
            leak(format!("{en} англ")),
            leak(format!(
                "М = Common.CommonModule(\"{en}.Объект{en}\");\nМ.Открыть();"
            )),
            target,
        ));
    }
    // Последовательность модуль менеджера имеет, но БСП её вид не принимает.
    modules.push("Sequences/Порядок/Ext/ManagerModule.bsl");
    cases.push(no(
        "последовательность",
        "М = ОбщегоНазначения.ОбщийМодуль(\"Последовательности.Порядок\");\nМ.Открыть();",
    ));
    let wrong = run_module_variable_cases_with(&modules, &cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Путь Конфигуратора `Catalogs/Tasks/Ext/ManagerModule.bsl` формально подходит
/// и под раскладку EDT (задача `Ext` в папке `Tasks`). Адрес берёт прочтение
/// Конфигуратора: справочник `Tasks`, а задачи `Ext` нет.
#[test]
fn manager_variable_path_read_as_configurator_first() {
    let cases = [
        manager(
            "справочник Tasks",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Tasks\");\nМ.Открыть();",
            "Catalogs/Tasks/Ext/ManagerModule.bsl::Открыть",
        ),
        no(
            "задача Ext",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Задачи.Ext\");\nМ.Открыть();",
        ),
        // Папка вида в другом регистре — та же папка.
        manager(
            "папка строчными",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Строчные\");\nМ.Открыть();",
            "catalogs/Строчные/Ext/ManagerModule.bsl::Открыть",
        ),
    ];
    let wrong = run_module_variable_cases_with(
        &[
            "Catalogs/Tasks/Ext/ManagerModule.bsl",
            "catalogs/Строчные/Ext/ManagerModule.bsl",
        ],
        &cases,
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Модуль менеджера в пачке задевает только процедуры с литералом фабрики этого
/// объекта, через переменную и прямой вызов; модуль менеджера другого объекта —
/// только свои. Процедура с неразобранным вызовом фабрики (`*`) зависит от
/// модуля менеджера любого из 16 видов; путь с двумя прочтениями задевает
/// литералы обоих.
#[test]
fn manager_variable_dependents_only_for_that_object() {
    let organizations = "Catalogs/Организации/Ext/ManagerModule.bsl";
    let rates = "InformationRegisters/Курсы/Ext/ManagerModule.bsl";
    let other = "Catalogs/Другой/Ext/ManagerModule.bsl";
    let tasks = "Catalogs/Tasks/Ext/ManagerModule.bsl";
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut st = fresh_storage(&tmp);
    {
        let conn = st.conn();
        mv_server_factory(conn, MV_COMMON);
        for path in [organizations, rates, other, tasks] {
            set_func(conn, ensure_file(conn, path), "Открыть", "() Экспорт");
        }
        let callers = [
            (
                "Documents/Заказ/Ext/ObjectModule.bsl",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\");\nМ.Открыть();",
                "М.Открыть",
            ),
            (
                "Documents/Счёт/Ext/ObjectModule.bsl",
                "ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\").Открыть();",
                "().ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\").Открыть",
            ),
            (
                "Documents/Акт/Ext/ObjectModule.bsl",
                "М = ОбщегоНазначения.ОбщийМодуль(\"РегистрыСведений.Курсы\");\nМ.Открыть();",
                "М.Открыть",
            ),
            (
                "Documents/Неразобранный/Ext/ObjectModule.bsl",
                // Вызов фабрики в графе есть, а в теле не найден: `*`.
                "М.Открыть();",
                "М.Открыть",
            ),
            (
                "Documents/Справочник/Ext/ObjectModule.bsl",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Tasks\");\nМ.Открыть();",
                "М.Открыть",
            ),
            (
                "Documents/Задача/Ext/ObjectModule.bsl",
                "М = ОбщегоНазначения.ОбщийМодуль(\"Задачи.Ext\");\nМ.Открыть();",
                "М.Открыть",
            ),
        ];
        for (path, body, callee) in callers {
            let id = ensure_file(conn, path);
            set_func_body(
                conn,
                id,
                "А",
                "()",
                &format!("Процедура А()\n{body}\nКонецПроцедуры"),
            );
            set_calls(
                conn,
                id,
                &[("А", "ОбщегоНазначения.ОбщийМодуль"), ("А", callee)],
            );
        }
    }
    run_index_extras(&repo, &mut st).unwrap();
    let of = |path: &str| {
        module_variable_dependents(st.conn(), &[path.to_string()], &HashSet::new()).unwrap()
    };
    let pair = |path: &str| (path.to_string(), "А".to_string());
    let unparsed = pair("Documents/Неразобранный/Ext/ObjectModule.bsl");
    assert_eq!(
        of(organizations),
        vec![
            pair("Documents/Заказ/Ext/ObjectModule.bsl"),
            unparsed.clone(),
            pair("Documents/Счёт/Ext/ObjectModule.bsl"),
        ]
    );
    assert_eq!(
        of(rates),
        vec![pair("Documents/Акт/Ext/ObjectModule.bsl"), unparsed.clone()]
    );
    assert_eq!(of(other), vec![unparsed.clone()]);
    assert!(module_variable_dependents(
        st.conn(),
        &[organizations.to_string()],
        &HashSet::from([organizations]),
    )
    .unwrap()
    .is_empty());
    assert_eq!(
        of(tasks),
        vec![
            pair("Documents/Задача/Ext/ObjectModule.bsl"),
            unparsed,
            pair("Documents/Справочник/Ext/ObjectModule.bsl"),
        ]
    );
    // Адрес определения в `get_callees` (`callee_path`) берётся из этой карты
    // графа: через переменную и напрямую вызов ведёт в модуль менеджера.
    let target = Some((organizations.to_string(), "Открыть".to_string()));
    let bound = |path: &str, callee: &str| {
        crate::qualified_callers::bound_callees(&st, path, "А")
            .at(callee, 1)
            .pop()
            .map(|(name, path)| (path, name))
    };
    assert_eq!(
        bound("Documents/Заказ/Ext/ObjectModule.bsl", "М.Открыть"),
        target
    );
    assert_eq!(
        bound(
            "Documents/Счёт/Ext/ObjectModule.bsl",
            "().ОбщегоНазначения.ОбщийМодуль(\"Справочники.Организации\").Открыть"
        ),
        target
    );
}

#[test]
fn legacy_factory_state_refreshes_dotted_names_only_once() {
    let st = Storage::open_in_memory().unwrap();
    st.apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
        .unwrap();
    let conn = st.conn();
    mv_server_factory(conn, MV_COMMON);
    rebuild_exported_procs(conn).unwrap();
    let legacy_key = "общегоназначения\tобщиймодуль";
    conn.execute(
        "INSERT INTO module_variable_state (repo, kind, key) VALUES (?1, 'factory', ?2)",
        params![REPO_DEFAULT, legacy_key],
    )
    .unwrap();
    let manager = "CommonModules/ВызовМенеджера/Ext/Module.bsl";
    for (path, literal) in [
        (manager, "справочники.items"),
        ("CommonModules/ОбычныйВызов/Ext/Module.bsl", "файлы"),
    ] {
        conn.execute(
            "INSERT INTO module_variable_users (repo, file, caller, qualifier, literal, variable) \
             VALUES (?1, ?2, 'П', 'общегоназначения', ?3, 'м')",
            params![REPO_DEFAULT, path, literal],
        )
        .unwrap();
    }
    let batch = [MV_COMMON.to_owned()];
    assert_eq!(
        module_variable_dependents(conn, &batch, &HashSet::new()).unwrap(),
        [(manager.to_owned(), "П".to_owned())]
    );
    assert!(module_variable_dependents(conn, &batch, &HashSet::new())
        .unwrap()
        .is_empty());
}

#[test]
fn full_graph_resolves_manager_only_methods_through_the_factory() {
    use code_index_core::parser::{bsl::BslParser, LanguageParser};

    let tmp = TempDir::new().unwrap();
    let mut storage = Storage::open_in_memory().unwrap();
    storage
        .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
        .unwrap();
    let conn = storage.conn();
    mv_server_factory(conn, MV_COMMON);
    let manager = "Catalogs/Items/Ext/ManagerModule.bsl";
    set_func(
        conn,
        ensure_file(conn, manager),
        "ОсобыйМетод",
        "() Экспорт",
    );
    let caller = "CommonModules/Вызов/Ext/Module.bsl";
    let body = r#"Процедура П()
    М = ОбщегоНазначения.ОбщийМодуль("Справочники.Items");
    М.ОсобыйМетод();
    ОбщегоНазначения.ОбщийМодуль("Справочники.Items").ОсобыйМетод();
КонецПроцедуры"#;
    let parsed = BslParser::new().parse(body, caller).unwrap();
    let file = ensure_file(conn, caller);
    set_func_body(conn, file, "П", "()", body);
    let calls: Vec<_> = parsed
        .calls
        .iter()
        .map(|edge| ("П", edge.callee.as_str()))
        .collect();
    set_calls(conn, file, &calls);
    run_index_extras(tmp.path(), &mut storage).unwrap();
    let addresses = crate::qualified_callers::bound_callees(&storage, caller, "П");
    let expected = ("ОсобыйМетод".to_owned(), manager.to_owned());
    assert_eq!(
        addresses.at("М.ОсобыйМетод", 1),
        std::slice::from_ref(&expected)
    );
    assert_eq!(
        addresses.at(
            "().ОбщегоНазначения.ОбщийМодуль(\"Справочники.Items\").ОсобыйМетод",
            1
        ),
        [expected]
    );
}

#[test]
fn manager_variable_callee_side_edit_matches_full_rebuild() {
    // Правка только модуля менеджера: пачка не содержит вызывающих файлов, но
    // их рёбра должны стать такими же, как при полном пересборе. Литерал у
    // вызывающего в Конфигураторе русский и в другом регистре, в EDT
    // английский; папка модуля — английская. Второй вызывающий — модуль формы:
    // без адреса правила (е) его вызов берёт правило (д).
    let not_exported: CalleeSideFile = |c, path| set_func(c, ensure_file(c, path), "Открыть", "()");
    let exported: CalleeSideFile =
        |c, path| set_func(c, ensure_file(c, path), "Открыть", "() Экспорт");
    let own: CalleeSideFile = |c, path| set_func(c, ensure_file(c, path), "д_Своя", "() Экспорт");
    let server: CalleeSideFile = mv_server_factory;
    let client: CalleeSideFile = mv_client_factory;
    let seed = |conn: &rusqlite::Connection,
                [common, caller, manager, _, form, form_object]: [&str; 6],
                changed: &str,
                state: Option<CalleeSideFile>| {
        let english = mv_english_factory(common);
        if common != changed {
            server(conn, common);
        }
        if manager != changed {
            exported(conn, manager);
        }
        if let Some(fill) = state {
            fill(conn, changed);
        }
        let (call, literal) = if english {
            ("Common.CommonModule", "\"Catalogs.Организации\"")
        } else {
            (
                "ОбщегоНазначения.ОбщийМодуль",
                "\"СПРАВОЧНИКИ.организации\"",
            )
        };
        // Через переменную и прямой вызов фабрики.
        let assign = format!("М = {call}({literal});");
        let direct = format!("().{call}({literal}).Открыть");
        exported(conn, form_object);
        for path in [caller, form] {
            let id = ensure_file(conn, path);
            set_func_body(
                conn,
                id,
                "А",
                "()",
                &format!(
                    "Процедура А()\n{assign}\nМ.Открыть();\n{call}({literal}).Открыть();\nКонецПроцедуры"
                ),
            );
            set_calls(conn, id, &[("А", call), ("А", "М.Открыть"), ("А", &direct)]);
        }
    };
    let cfg = [
        MV_COMMON,
        "Documents/Заказ/Ext/ObjectModule.bsl",
        "Catalogs/Организации/Ext/ManagerModule.bsl",
        "Addon/Catalogs/Организации/Ext/ManagerModule.bsl",
        "Documents/Счёт/Forms/Форма/Ext/Form/Module.bsl",
        "Documents/Счёт/Ext/ObjectModule.bsl",
    ];
    let edt = [
        "src/CommonModules/Common/Module.bsl",
        "src/Documents/Заказ/ObjectModule.bsl",
        "src/Catalogs/Организации/ManagerModule.bsl",
        "Ext1/src/Catalogs/Организации/ManagerModule.bsl",
        "src/Documents/Счёт/Forms/Форма/Module.bsl",
        "src/Documents/Счёт/ObjectModule.bsl",
    ];
    for (paths, is_edt) in [(cfg, false), (edt, true)] {
        let (common, manager, ext) = (paths[0], paths[2], paths[3]);
        let cases: [(&str, &str, Option<CalleeSideFile>, Option<CalleeSideFile>); 9] = [
            // Правка фабрики: ветка модуля менеджера пропала или появилась.
            (
                "фабрика без ветки менеджера",
                common,
                Some(server),
                Some(client),
            ),
            (
                "фабрика с веткой менеджера",
                common,
                Some(client),
                Some(server),
            ),
            (
                "Экспорт добавлен",
                manager,
                Some(not_exported),
                Some(exported),
            ),
            ("Экспорт снят", manager, Some(exported), Some(not_exported)),
            ("модуль удалён", manager, Some(exported), None),
            ("модуль появился", manager, None, Some(exported)),
            // Второй модуль менеджера объекта (расширение) экспортирует тот же
            // метод: адреса больше нет, он возвращается после удаления модуля.
            ("второй модуль добавлен", ext, None, Some(exported)),
            ("второй модуль удалён", ext, Some(exported), None),
            (
                "у второго модуля свой метод",
                ext,
                Some(exported),
                Some(own),
            ),
        ];
        for (name, changed, before, after) in cases {
            let full = |state| {
                let tmp = TempDir::new().unwrap();
                let repo = tmp.path().join("repo");
                std::fs::create_dir(&repo).unwrap();
                let mut st = fresh_storage(&tmp);
                seed(st.conn(), paths, changed, state);
                run_index_extras(&repo, &mut st).unwrap();
                snapshot_direct_keys(st.conn())
            };
            let truth = full(after);
            assert_ne!(
                full(before),
                truth,
                "{name}: сценарий не меняет граф (EDT: {is_edt})"
            );

            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir(&repo).unwrap();
            let mut st = fresh_storage(&tmp);
            seed(st.conn(), paths, changed, before);
            run_index_extras(&repo, &mut st).unwrap();
            callee_side_apply(st.conn(), changed, after);
            let (changed_files, deleted_files) = match after {
                Some(_) => (vec![repo.join(changed)], vec![]),
                None => (vec![], vec![repo.join(changed)]),
            };
            if is_edt {
                run_incremental_extras_edt(&repo, &mut st, &changed_files, &deleted_files).unwrap();
            } else {
                run_incremental_extras(&repo, &mut st, &changed_files, &deleted_files).unwrap();
            }
            assert_eq!(
                snapshot_direct_keys(st.conn()),
                truth,
                "{name}: граф после пачки только с модулем менеджера != полному пересбору (EDT: {is_edt})"
            );
        }
    }
}

#[test]
fn manager_factory_must_return_the_manager_for_the_original_name() {
    use code_index_core::parser::{bsl::BslParser, LanguageParser};
    const TARGET: &str = "Catalogs/Items/Ext/ManagerModule.bsl";
    const COMMON: &str = "CommonModules/Файлы/Ext/Module.bsl";
    let tmp = TempDir::new().unwrap();
    let mut st = Storage::open_in_memory().unwrap();
    st.apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
        .unwrap();
    let conn = st.conn();
    for path in [TARGET, COMMON] {
        set_func(conn, ensure_file(conn, path), "Открыть", "() Экспорт");
    }
    let dotted = "Справочники.Items";
    let guard = "Если СтрЧислоВхождений(Имя, \".\") = 1 Тогда";
    let manager = "Возврат СерверныйМодульМенеджера(Имя);";
    let guarded_body = |statement: &str| format!("{guard}\n{statement}\nКонецЕсли;");
    let fixtures = [
        ("Серверная", guarded_body(manager), dotted, TARGET, 2),
        (
            "СервернаяБСП",
            format!("Если Метаданные.ОбщиеМодули.Найти(Имя) <> Неопределено Тогда\nЕсли Истина Тогда\nМодуль = Вычислить(Имя);\nКонецЕсли;\nИначе{guard}\n{manager}\nИначе\nМодуль = Неопределено;\nКонецЕсли;\nВозврат Модуль;"),
            dotted,
            TARGET,
            2,
        ),
        ("Клиентская", "Возврат Вычислить(Имя);".to_owned(), dotted, TARGET, 0),
        ("ОбычныйМодуль", "Возврат Вычислить(Имя);".to_owned(), "Файлы", COMMON, 2),
        (
            "ОтброшенныйРезультат",
            guarded_body("СерверныйМодульМенеджера(Имя);\nВозврат Неопределено;"),
            dotted,
            TARGET,
            0,
        ),
        (
            "ДругоеИмя",
            guarded_body("Возврат СерверныйМодульМенеджера(\"Справочники.Другой\");"),
            dotted,
            TARGET,
            0,
        ),
        (
            "ПодменаИмени",
            guarded_body("Имя = \"Справочники.Другой\";\nВозврат СерверныйМодульМенеджера(Имя);"),
            dotted,
            TARGET,
            0,
        ),
        (
            "НедостижимаяВетка",
            format!("Если Ложь Тогда\n{}\nКонецЕсли;\nВозврат Неопределено;", guarded_body(manager)),
            dotted,
            TARGET,
            0,
        ),
        (
            "ЧужойМетод",
            guarded_body("Возврат ДругойМодуль.СерверныйМодульМенеджера(Имя);"),
            dotted,
            TARGET,
            0,
        ),
    ];
    let mut scenarios = Vec::new();
    for (i, (factory, statements, literal, expected_path, expected_count)) in
        fixtures.into_iter().enumerate()
    {
        let factory_path = format!("CommonModules/{factory}/Ext/Module.bsl");
        let body = format!("Функция ОбщийМодуль(Имя) Экспорт\n{statements}\nКонецФункции");
        set_func_body(
            conn,
            ensure_file(conn, &factory_path),
            "ОбщийМодуль",
            "(Имя) Экспорт",
            &body,
        );
        let caller_path = format!("CommonModules/Проверка{i}/Ext/Module.bsl");
        let body = format!("Процедура Проверить()\nМ = {factory}.ОбщийМодуль(\"{literal}\");\nМ.Открыть();\n{factory}.ОбщийМодуль(\"{literal}\").Открыть();\nКонецПроцедуры");
        let parsed = BslParser::new().parse(&body, &caller_path).unwrap();
        let caller_id = ensure_file(conn, &caller_path);
        set_func_body(conn, caller_id, "Проверить", "()", &body);
        let edges = parsed
            .calls
            .iter()
            .map(|edge| ("Проверить", edge.callee.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            edges
                .iter()
                .filter(|(_, c)| c.ends_with(".Открыть"))
                .count(),
            2
        );
        set_calls(conn, caller_id, &edges);
        scenarios.push((factory, literal, caller_path, expected_path, expected_count));
    }
    run_index_extras(tmp.path(), &mut st).unwrap();
    let mut errors = Vec::new();
    for (factory, literal, caller, expected_path, expected_count) in scenarios {
        let bound = crate::qualified_callers::bound_callees(&st, &caller, "Проверить");
        let edges = bound
            .targets()
            .filter(|(method, path)| path == expected_path && method == "Открыть")
            .collect::<Vec<_>>();
        eprintln!(
            "{factory} {literal}: expected={expected_count}, observed={}, edges={edges:?}",
            edges.len()
        );
        if edges.len() != expected_count {
            errors.push((factory, literal, expected_count, edges.len()));
        }
    }
    assert!(errors.is_empty(), "unexpected manager bindings: {errors:?}");
}

/// Точечное обновление подписки выгрузки Конфигуратора переписывает признак
/// заимствования: собственная подписка, ставшая заимствованной, получает
/// `adopted = 1`. Прежняя строка удаляется до вставки, так что признак пишет
/// сама вставка.
#[test]
fn incremental_xml_subscription_rewrites_adopted_flag() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(&repo.join("Configuration.xml"), "<Configuration/>");
    let sub = repo.join("EventSubscriptions/Подписка.xml");
    write(
        &sub,
        r#"<MetaDataObject xmlns:v8="urn:v8"><EventSubscription><Properties>
        <Name>Подписка</Name><Source><v8:Type>cfg:DocumentObject.Заказ</v8:Type></Source>
        <Event>OnWrite</Event><Handler>Модуль.Процедура</Handler></Properties></EventSubscription></MetaDataObject>"#,
    );
    let storage = fresh_storage(&tmp);
    let scan = RepoScan::build(&repo);
    index_event_subscriptions(&scan, storage.conn()).unwrap();
    let row = || {
        storage
            .conn()
            .query_row(
                "SELECT adopted, event, handler_module, handler_proc FROM event_subscriptions",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .unwrap()
    };
    assert_eq!(row().0, 0);
    write(
        &sub,
        r#"<MetaDataObject xmlns:v8="urn:v8"><EventSubscription><Properties>
        <ObjectBelonging>Adopted</ObjectBelonging><Name>Подписка</Name>
        <Source><v8:Type>cfg:DocumentObject.Заказ</v8:Type></Source></Properties></EventSubscription></MetaDataObject>"#,
    );
    update_event_subscription_for_file(&repo, storage.conn(), &sub).unwrap();
    // Прежние событие и обработчик не остаются: по пустым полям ищется основа.
    assert_eq!(row(), (1, String::new(), String::new(), String::new()));
}

/// Точечное обновление `.mdo` подписки в раскладке 1C:EDT пишет признак
/// заимствования, как и полный проход.
#[test]
fn edt_incremental_subscription_writes_adopted_flag() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand(&repo);
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let mdo = repo
        .join("src")
        .join("EventSubscriptions")
        .join("Подписка")
        .join("Подписка.mdo");
    write(
        &mdo,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:EventSubscription xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="s" extendedConfigurationObject="b">
  <name>Подписка</name>
  <objectBelonging>Adopted</objectBelonging>
  <source><types>DocumentObject.Заказ</types></source>
</mdclass:EventSubscription>"#,
    );
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&mdo), &[]).unwrap();
    let row = |storage: &Storage| -> (i64, String, String, String, String) {
        storage
            .conn()
            .query_row(
                "SELECT adopted, event, handler_proc, source_path, sources_json \
                 FROM event_subscriptions WHERE name = 'Подписка'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap()
    };
    let expected = (
        1,
        String::new(),
        String::new(),
        // Путь и приставка источника — как у выгрузки Конфигуратора (#213).
        "src/EventSubscriptions/Подписка/Подписка.mdo".to_string(),
        r#"["cfg:DocumentObject.Заказ"]"#.to_string(),
    );
    assert_eq!(row(&storage), expected);
    run_index_extras(&repo, &mut storage).unwrap();
    assert_eq!(row(&storage), expected);
}

// ── #120: одноимённые вложенные подсистемы ─────────────────────────────────

#[test]
fn subsystem_full_name_follows_parent_chain() {
    let dir = Path::new("/r/Subsystems");
    let full = |rel: &str| subsystem_full_name(dir, &dir.join(rel));
    // Конфигуратор: верхний уровень, вложенная, второй уровень.
    assert_eq!(full("A.xml").as_deref(), Some("Subsystem.A"));
    assert_eq!(
        full("A/Subsystems/B.xml").as_deref(),
        Some("Subsystem.A.Subsystem.B")
    );
    assert_eq!(
        full("A/Subsystems/B/Subsystems/C.xml").as_deref(),
        Some("Subsystem.A.Subsystem.B.Subsystem.C")
    );
    // EDT: описание в каталоге своего имени.
    assert_eq!(full("A/A.mdo").as_deref(), Some("Subsystem.A"));
    assert_eq!(
        full("A/Subsystems/B/B.mdo").as_deref(),
        Some("Subsystem.A.Subsystem.B")
    );
    // Не описания подсистем: служебные файлы, чужая промежуточная папка,
    // `.mdo` не в каталоге своего имени, путь вне папки `Subsystems`.
    assert_eq!(full("A/Ext/CommandInterface.xml"), None);
    assert_eq!(full("A/Forms/B.xml"), None);
    assert_eq!(full("A/Subsystems/B/C.mdo"), None);
    assert_eq!(full("A/Subsystems"), None);
    assert_eq!(
        subsystem_full_name(dir, Path::new("/r/Catalogs/A.xml")),
        None
    );
}

fn namesake_subsystem_xml(name: &str, synonym: &str, items: &[&str]) -> String {
    let content: String = items
        .iter()
        .map(|i| format!("<xr:Item xsi:type=\"xr:MDObjectRef\">{i}</xr:Item>"))
        .collect();
    format!(
        "<?xml version=\"1.0\"?>\n<MetaDataObject xmlns:xr=\"x\" xmlns:xsi=\"y\" xmlns:v8=\"v\">\
         <Subsystem><Properties><Name>{name}</Name>\
         <Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>{synonym}</v8:content></v8:item></Synonym>\
         <Content>{content}</Content></Properties><ChildObjects/></Subsystem></MetaDataObject>"
    )
}

/// Путь относительно `Subsystems`, полное имя, синоним и состав подсистемы.
type NamesakeSubsystem = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
);

/// Пути описаний подсистем фикстуры тёзок относительно `Subsystems`, полные
/// имена, синонимы и состав. «ЭлектронныеДокументы» — у трёх родителей (один
/// на втором уровне), «Производство» — верхнеуровневая и вложенная тёзка,
/// «Розница» — контроль без тёзок.
const NAMESAKE_SUBSYSTEMS: &[NamesakeSubsystem] = &[
    (
        "Производство",
        "Subsystem.Производство",
        "Производство верх",
        &["Catalog.Цеха"],
    ),
    ("Справочники", "Subsystem.Справочники", "Справочники", &[]),
    (
        "Справочники/Subsystems/Производство",
        "Subsystem.Справочники.Subsystem.Производство",
        "Производство в справочниках",
        &["Catalog.Номенклатура"],
    ),
    (
        "Продажи",
        "Subsystem.Продажи",
        "Продажи",
        &["Document.Реализация"],
    ),
    (
        "Продажи/Subsystems/ЭлектронныеДокументы",
        "Subsystem.Продажи.Subsystem.ЭлектронныеДокументы",
        "ЭД продаж",
        &["Document.ЭДПродажи", "Catalog.Общий"],
    ),
    (
        "Продажи/Subsystems/Розница",
        "Subsystem.Продажи.Subsystem.Розница",
        "Розница",
        &["Catalog.Кассы"],
    ),
    (
        "Продажи/Subsystems/Розница/Subsystems/ЭлектронныеДокументы",
        "Subsystem.Продажи.Subsystem.Розница.Subsystem.ЭлектронныеДокументы",
        "ЭД розницы",
        &["Document.ЧекЭД"],
    ),
    ("Покупки", "Subsystem.Покупки", "Покупки", &[]),
    (
        "Покупки/Subsystems/ЭлектронныеДокументы",
        "Subsystem.Покупки.Subsystem.ЭлектронныеДокументы",
        "ЭД покупок",
        &["Document.ЭДПокупки", "Catalog.Общий"],
    ),
];

fn leaf_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap()
}

fn config_dump_info_for(full_names: &[&str]) -> String {
    let rows: String = full_names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            format!(
                "<Metadata name=\"{n}\" id=\"00000000-0000-0000-0000-{i:012}\" \
                 configVersion=\"v{i}\"/>\n"
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\"?>\n<ConfigDumpInfo configVersion=\"v0\">\n{rows}</ConfigDumpInfo>"
    )
}

fn write_namesake_subsystems_xml(repo: &Path) {
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <Subsystem>Производство</Subsystem>
  <Subsystem>Справочники</Subsystem>
  <Subsystem>Продажи</Subsystem>
  <Subsystem>Покупки</Subsystem>
</ChildObjects></Configuration></MetaDataObject>"#,
    );
    for (rel, _, synonym, items) in NAMESAKE_SUBSYSTEMS {
        write(
            &repo.join("Subsystems").join(format!("{rel}.xml")),
            &namesake_subsystem_xml(leaf_name(rel), synonym, items),
        );
    }
    let names: Vec<&str> = NAMESAKE_SUBSYSTEMS.iter().map(|s| s.1).collect();
    write(
        &repo.join("ConfigDumpInfo.xml"),
        &config_dump_info_for(&names),
    );
    // Права ролей адресуют вложенные подсистемы той же цепочкой родителей.
    write(
        &repo
            .join("Roles")
            .join("Роль1")
            .join("Ext")
            .join("Rights.xml"),
        r#"<?xml version="1.0"?>
<Rights xmlns="r">
<object><name>Subsystem.Производство</name><right><name>View</name><value>true</value></right></object>
<object><name>Subsystem.Справочники.Subsystem.Производство</name><right><name>View</name><value>true</value></right></object>
<object><name>Subsystem.Продажи.Subsystem.ЭлектронныеДокументы</name><right><name>View</name><value>true</value></right></object>
<object><name>Subsystem.Покупки.Subsystem.ЭлектронныеДокументы</name><right><name>View</name><value>true</value></right></object>
<object><name>Subsystem.Продажи.Subsystem.Розница.Subsystem.ЭлектронныеДокументы</name><right><name>View</name><value>true</value></right></object>
</Rights>"#,
    );
}

type SubsystemSnapshot = (Vec<(String, Option<String>)>, Vec<(String, String)>);

/// Подсистемы реестра `(full_name, synonym)` и рёбра состава
/// `(from_object, to_object)` — по порядку, для сравнения снимков.
fn subsystem_snapshot(conn: &rusqlite::Connection) -> SubsystemSnapshot {
    let mut st = conn
        .prepare(
            "SELECT full_name, synonym FROM metadata_objects \
             WHERE meta_type = 'Subsystem' ORDER BY full_name",
        )
        .unwrap();
    let objects = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut st = conn
        .prepare(
            "SELECT from_object, to_object FROM data_links \
             WHERE link_kind = 'subsystem_content' ORDER BY from_object, to_object",
        )
        .unwrap();
    let edges = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    (objects, edges)
}

fn content_of(conn: &rusqlite::Connection, from: &str) -> Vec<String> {
    let mut st = conn
        .prepare(
            "SELECT to_object FROM data_links WHERE link_kind = 'subsystem_content' \
             AND from_object = ?1 ORDER BY to_object",
        )
        .unwrap();
    st.query_map(params![from], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn assert_namesakes_separated(conn: &rusqlite::Connection, expected: &[NamesakeSubsystem]) {
    let (objects, _) = subsystem_snapshot(conn);
    let mut want: Vec<(String, Option<String>)> = expected
        .iter()
        .map(|(_, full, syn, _)| (full.to_string(), Some(syn.to_string())))
        .collect();
    want.sort();
    assert_eq!(objects, want, "каждый родитель даёт собственный узел");
    for (_, full, _, items) in expected {
        let mut want: Vec<String> = items.iter().map(|s| s.to_string()).collect();
        want.sort();
        assert_eq!(content_of(conn, full), want, "состав {full}");
    }
    // Листовые «призраки» тёзок не заводятся.
    assert!(content_of(conn, "Subsystem.ЭлектронныеДокументы").is_empty());
}

#[test]
fn nested_namesake_subsystems_keep_own_content_xml() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write_namesake_subsystems_xml(&repo);
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();

    assert_namesakes_separated(conn, NAMESAKE_SUBSYSTEMS);
    // Обратное направление: общий объект состава видит обоих владельцев.
    let mut st = conn
        .prepare(
            "SELECT from_object FROM data_links WHERE link_kind = 'subsystem_content' \
             AND to_object = 'Catalog.Общий' ORDER BY from_object",
        )
        .unwrap();
    let owners: Vec<String> = st
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        owners,
        vec![
            "Subsystem.Покупки.Subsystem.ЭлектронныеДокументы".to_string(),
            "Subsystem.Продажи.Subsystem.ЭлектронныеДокументы".to_string(),
        ]
    );
    // Имя в правах ролей совпадает с ключом реестра для каждой подсистемы.
    let unmatched: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT r.object_name) FROM role_rights r \
             LEFT JOIN metadata_objects m ON m.full_name = r.object_name \
             WHERE r.object_name LIKE 'Subsystem.%' AND m.full_name IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let granted: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT object_name) FROM role_rights WHERE object_name LIKE 'Subsystem.%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!((granted, unmatched), (5, 0));
}

#[test]
fn nested_namesake_subsystems_incremental_matches_full_xml() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write_namesake_subsystems_xml(&repo);
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let full_of = |repo: &Path| {
        let tmp = TempDir::new().unwrap();
        let mut st = fresh_storage(&tmp);
        run_index_extras(repo, &mut st).unwrap();
        subsystem_snapshot(st.conn())
    };

    // Правка одной из тёзок: новый синоним и состав. Верхнеуровневая
    // одноимённая и тёзка у другого родителя не должны измениться.
    let purchases = repo
        .join("Subsystems")
        .join("Покупки/Subsystems/ЭлектронныеДокументы.xml");
    write(
        &purchases,
        &namesake_subsystem_xml(
            "ЭлектронныеДокументы",
            "ЭД закупок",
            &["Document.ЭДПокупки", "Catalog.Новый"],
        ),
    );
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&purchases), &[]).unwrap();
    let after_edit = subsystem_snapshot(storage.conn());
    assert_eq!(
        after_edit,
        full_of(&repo),
        "правка: инкремент = полный пересбор"
    );
    let mut expected: Vec<NamesakeSubsystem> = NAMESAKE_SUBSYSTEMS.to_vec();
    let edited: &[&str] = &["Document.ЭДПокупки", "Catalog.Новый"];
    for e in expected.iter_mut() {
        if e.1 == "Subsystem.Покупки.Subsystem.ЭлектронныеДокументы" {
            e.2 = "ЭД закупок";
            e.3 = edited;
        }
    }
    assert_namesakes_separated(storage.conn(), &expected);

    // Удаление вложенной тёзки вместе с её строкой описи: каскад снимает
    // только её узел и рёбра.
    std::fs::remove_file(&purchases).unwrap();
    let names: Vec<&str> = expected
        .iter()
        .map(|s| s.1)
        .filter(|n| *n != "Subsystem.Покупки.Subsystem.ЭлектронныеДокументы")
        .collect();
    let cdi = repo.join("ConfigDumpInfo.xml");
    write(&cdi, &config_dump_info_for(&names));
    run_incremental_extras(
        &repo,
        &mut storage,
        std::slice::from_ref(&cdi),
        std::slice::from_ref(&purchases),
    )
    .unwrap();
    assert_eq!(
        subsystem_snapshot(storage.conn()),
        full_of(&repo),
        "удаление: инкремент = полный пересбор"
    );
    expected.retain(|e| e.1 != "Subsystem.Покупки.Subsystem.ЭлектронныеДокументы");
    assert_namesakes_separated(storage.conn(), &expected);

    // Вложенная тёзка верхнеуровневой подсистемы: правка, затем удаление.
    // `Subsystem.Производство` сохраняет строку, синоним и состав.
    let nested_prod = repo
        .join("Subsystems")
        .join("Справочники/Subsystems/Производство.xml");
    write(
        &nested_prod,
        &namesake_subsystem_xml("Производство", "Цеха справочников", &["Catalog.Новый"]),
    );
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&nested_prod), &[]).unwrap();
    assert_eq!(subsystem_snapshot(storage.conn()), full_of(&repo));
    assert_eq!(
        content_of(storage.conn(), "Subsystem.Производство"),
        vec!["Catalog.Цеха"]
    );
    std::fs::remove_file(&nested_prod).unwrap();
    let names: Vec<&str> = names
        .into_iter()
        .filter(|n| *n != "Subsystem.Справочники.Subsystem.Производство")
        .collect();
    write(&cdi, &config_dump_info_for(&names));
    run_incremental_extras(
        &repo,
        &mut storage,
        std::slice::from_ref(&cdi),
        std::slice::from_ref(&nested_prod),
    )
    .unwrap();
    assert_eq!(subsystem_snapshot(storage.conn()), full_of(&repo));
    expected.retain(|e| e.1 != "Subsystem.Справочники.Subsystem.Производство");
    assert_namesakes_separated(storage.conn(), &expected);
}

#[test]
fn leaf_named_subsystem_rows_of_old_index_removed_on_rebuild() {
    // Индекс прежней версии хранил вложенную подсистему под листовым именем.
    // Подъём версии фаз меняет отпечаток, и пересбор снимает такие строки:
    // `Subsystem.Производство` остаётся только с собственным составом.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write_namesake_subsystems_xml(&repo);
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    {
        let conn = storage.conn();
        conn.execute(
            "INSERT INTO metadata_objects (repo, full_name, meta_type, name) \
             VALUES (?1, 'Subsystem.ЭлектронныеДокументы', 'Subsystem', 'ЭлектронныеДокументы')",
            params![REPO_DEFAULT],
        )
        .unwrap();
        for (from, to) in [
            ("Subsystem.ЭлектронныеДокументы", "Document.ЭДПродажи"),
            ("Subsystem.Производство", "Catalog.Номенклатура"),
        ] {
            conn.execute(
                "INSERT INTO data_links (repo, from_object, from_path, to_object, link_kind, is_composite, is_universal) \
                 VALUES (?1, ?2, '', ?3, 'subsystem_content', 0, 0)",
                params![REPO_DEFAULT, from, to],
            )
            .unwrap();
        }
        // Отметка фаз прежней версии: отпечаток другой.
        conn.execute(
            "UPDATE index_state SET value = '0' WHERE key = 'extras_resume_fp'",
            [],
        )
        .unwrap();
    }
    run_index_extras(&repo, &mut storage).unwrap();
    let conn = storage.conn();
    let ghost: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM metadata_objects WHERE full_name = 'Subsystem.ЭлектронныеДокументы'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ghost, 0);
    assert_namesakes_separated(conn, NAMESAKE_SUBSYSTEMS);
}

fn namesake_subsystem_mdo(name: &str, synonym: &str, items: &[&str]) -> String {
    let content: String = items
        .iter()
        .map(|i| format!("  <content>{i}</content>\n"))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <mdclass:Subsystem xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"s\">\n\
         <name>{name}</name>\n<synonym><key>ru</key><value>{synonym}</value></synonym>\n{content}\
         </mdclass:Subsystem>"
    )
}

fn namesake_mdo_path(repo: &Path, rel: &str) -> std::path::PathBuf {
    repo.join("src")
        .join("Subsystems")
        .join(rel)
        .join(format!("{}.mdo", leaf_name(rel)))
}

#[test]
fn nested_namesake_subsystems_edt_full_and_incremental() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand(&repo);
    for (rel, _, synonym, items) in NAMESAKE_SUBSYSTEMS {
        write(
            &namesake_mdo_path(&repo, rel),
            &namesake_subsystem_mdo(leaf_name(rel), synonym, items),
        );
    }
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    assert_namesakes_separated(storage.conn(), NAMESAKE_SUBSYSTEMS);

    let full_of = |repo: &Path| {
        let tmp = TempDir::new().unwrap();
        let mut st = fresh_storage(&tmp);
        run_index_extras(repo, &mut st).unwrap();
        subsystem_snapshot(st.conn())
    };

    // Правка вложенной тёзки и удаление вложенной «Производство»:
    // верхнеуровневая одноимённая сохраняет строку и состав.
    let purchases = namesake_mdo_path(&repo, "Покупки/Subsystems/ЭлектронныеДокументы");
    write(
        &purchases,
        &namesake_subsystem_mdo("ЭлектронныеДокументы", "ЭД закупок", &["Catalog.Новый"]),
    );
    let nested_prod = namesake_mdo_path(&repo, "Справочники/Subsystems/Производство");
    std::fs::remove_file(&nested_prod).unwrap();
    run_incremental_extras_edt(
        &repo,
        &mut storage,
        std::slice::from_ref(&purchases),
        std::slice::from_ref(&nested_prod),
    )
    .unwrap();
    assert_eq!(subsystem_snapshot(storage.conn()), full_of(&repo));
    let edited: &[&str] = &["Catalog.Новый"];
    let mut expected: Vec<NamesakeSubsystem> = NAMESAKE_SUBSYSTEMS
        .iter()
        .copied()
        .filter(|e| e.1 != "Subsystem.Справочники.Subsystem.Производство")
        .collect();
    for e in expected.iter_mut() {
        if e.1 == "Subsystem.Покупки.Subsystem.ЭлектронныеДокументы" {
            e.2 = "ЭД закупок";
            e.3 = edited;
        }
    }
    assert_namesakes_separated(storage.conn(), &expected);
}

// ── #122: тип значения характеристик ПВХ в графе связей ───────────────────

fn value_type_ccv_xml(types: &[&str]) -> String {
    let types: String = types
        .iter()
        .map(|t| format!("<v8:Type>{t}</v8:Type>"))
        .collect();
    format!(
        "<?xml version=\"1.0\"?>\n<MetaDataObject xmlns:v8=\"v\">\
         <ChartOfCharacteristicTypes uuid=\"c1\"><Properties><Name>ВидыСубконто</Name>\
         <Type>{types}</Type></Properties><ChildObjects>\
         <Attribute uuid=\"a1\"><Properties><Name>Склад</Name>\
         <Type><v8:Type>cfg:CatalogRef.Склады</v8:Type></Type></Properties></Attribute>\
         </ChildObjects></ChartOfCharacteristicTypes></MetaDataObject>"
    )
}

/// Рёбра графа, касающиеся ПВХ: `(from_object, from_path, to_object, link_kind)`.
fn ccv_edges(conn: &rusqlite::Connection) -> Vec<(String, String, String, String)> {
    let mut st = conn
        .prepare(
            "SELECT from_object, from_path, to_object, link_kind FROM data_links \
             WHERE from_object = 'ChartOfCharacteristicTypes.ВидыСубконто' \
             ORDER BY link_kind, from_path, to_object",
        )
        .unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Кто ссылается на объект: `(from_object, link_kind)` — обратное направление.
fn incoming(conn: &rusqlite::Connection, to: &str) -> Vec<(String, String)> {
    let mut st = conn
        .prepare(
            "SELECT from_object, link_kind FROM data_links WHERE to_object = ?1 \
             ORDER BY from_object, link_kind",
        )
        .unwrap();
    st.query_map(params![to], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn characteristic_value_type_edges_full_and_incremental_xml() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("Configuration.xml"),
        r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <ChartOfCharacteristicTypes>ВидыСубконто</ChartOfCharacteristicTypes>
</ChildObjects></Configuration></MetaDataObject>"#,
    );
    let ccv = repo
        .join("ChartsOfCharacteristicTypes")
        .join("ВидыСубконто.xml");
    write(
        &ccv,
        &value_type_ccv_xml(&[
            "cfg:CatalogRef.Склады",
            "cfg:CatalogRef.Организации",
            "xs:string",
        ]),
    );
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let ccv_name = "ChartOfCharacteristicTypes.ВидыСубконто".to_string();
    let edge = |path: &str, to: &str, kind: &str| {
        (
            ccv_name.clone(),
            path.to_string(),
            to.to_string(),
            kind.to_string(),
        )
    };
    assert_eq!(
        ccv_edges(storage.conn()),
        vec![
            edge("Склад", "Catalog.Склады", "attr"),
            edge("Type", "Catalog.Организации", "value_type"),
            edge("Type", "Catalog.Склады", "value_type"),
        ]
    );
    // Обратное направление: справочник видит ПВХ и по реквизиту, и по типу.
    assert_eq!(
        incoming(storage.conn(), "Catalog.Склады"),
        vec![
            (ccv_name.clone(), "attr".to_string()),
            (ccv_name.clone(), "value_type".to_string()),
        ]
    );

    // Правка типа значения: инкремент совпадает с полным пересбором.
    write(
        &ccv,
        &value_type_ccv_xml(&["cfg:DocumentRef.АвансовыйОтчет"]),
    );
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&ccv), &[]).unwrap();
    let tmp2 = TempDir::new().unwrap();
    let mut full = fresh_storage(&tmp2);
    run_index_extras(&repo, &mut full).unwrap();
    assert_eq!(ccv_edges(storage.conn()), ccv_edges(full.conn()));
    assert_eq!(
        ccv_edges(storage.conn()),
        vec![
            edge("Склад", "Catalog.Склады", "attr"),
            edge("Type", "Document.АвансовыйОтчет", "value_type"),
        ]
    );
    assert!(incoming(storage.conn(), "Catalog.Организации").is_empty());
}

#[test]
fn characteristic_value_type_edges_full_and_incremental_edt() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand(&repo);
    let mdo = |types: &[&str]| {
        let types: String = types
            .iter()
            .map(|t| format!("<types>{t}</types>"))
            .collect();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <mdclass:ChartOfCharacteristicTypes xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\">\n\
             <name>ВидыСубконто</name>\n<type>{types}</type>\n\
             <attributes><name>Склад</name><type><types>CatalogRef.Склады</types></type></attributes>\n\
             </mdclass:ChartOfCharacteristicTypes>"
        )
    };
    let path = repo
        .join("src")
        .join("ChartsOfCharacteristicTypes")
        .join("ВидыСубконто")
        .join("ВидыСубконто.mdo");
    write(&path, &mdo(&["CatalogRef.Склады", "Boolean"]));
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let ccv_name = "ChartOfCharacteristicTypes.ВидыСубконто".to_string();
    assert_eq!(
        incoming(storage.conn(), "Catalog.Склады"),
        vec![
            (ccv_name.clone(), "attr".to_string()),
            (ccv_name.clone(), "value_type".to_string()),
        ]
    );

    write(&path, &mdo(&["CatalogRef.Организации"]));
    run_incremental_extras_edt(&repo, &mut storage, std::slice::from_ref(&path), &[]).unwrap();
    let tmp2 = TempDir::new().unwrap();
    let mut full = fresh_storage(&tmp2);
    run_index_extras(&repo, &mut full).unwrap();
    assert_eq!(ccv_edges(storage.conn()), ccv_edges(full.conn()));
    assert_eq!(
        incoming(storage.conn(), "Catalog.Организации"),
        vec![(ccv_name.clone(), "value_type".to_string())]
    );
    assert_eq!(
        incoming(storage.conn(), "Catalog.Склады"),
        vec![(ccv_name, "attr".to_string())]
    );
}

// ── #123: подписи синонима по языкам ──────────────────────────────────────

/// `(full_name, synonym, synonyms_json)` всех объектов — для сверки полного и
/// инкрементального пути.
fn synonym_snapshot(conn: &rusqlite::Connection) -> Vec<(String, Option<String>, Option<String>)> {
    let mut st = conn
        .prepare(
            "SELECT full_name, synonym, synonyms_json FROM metadata_objects \
             WHERE repo = 'default' ORDER BY full_name",
        )
        .unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn labels_of(conn: &rusqlite::Connection, full_name: &str) -> (Option<String>, Option<String>) {
    conn.query_row(
        "SELECT synonym, synonyms_json FROM metadata_objects WHERE full_name = ?1",
        params![full_name],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

fn header_xml(kind: &str, name: &str, items: &[(&str, &str)], belonging: Option<&str>) -> String {
    let items: String = items
        .iter()
        .map(|(l, t)| {
            format!("<v8:item><v8:lang>{l}</v8:lang><v8:content>{t}</v8:content></v8:item>")
        })
        .collect();
    let belonging = belonging
        .map(|b| format!("<ObjectBelonging>{b}</ObjectBelonging>"))
        .unwrap_or_default();
    format!(
        "<MetaDataObject xmlns:v8=\"http://v8.1c.ru/8.1/data/core\"><{kind}><Properties>\
         <Name>{name}</Name><Synonym>{items}</Synonym>{belonging}</Properties>\
         <ChildObjects/></{kind}></MetaDataObject>"
    )
}

fn translations_stand(repo: &Path) {
    write(
        &repo.join("base").join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Товары</Catalog><CommonModule>ОборудованиеПовтИсп</CommonModule><Subsystem>Продажи</Subsystem></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo.join("base").join("Catalogs").join("Товары.xml"),
        &header_xml(
            "Catalog",
            "Товары",
            &[("ru", "Товары"), ("en", "Goods")],
            None,
        ),
    );
    write(
        &repo
            .join("base")
            .join("CommonModules")
            .join("ОборудованиеПовтИсп.xml"),
        &header_xml(
            "CommonModule",
            "ОборудованиеПовтИсп",
            &[
                ("en", "TM peripherals"),
                ("ru", "Подключаемое оборудование"),
            ],
            None,
        ),
    );
    write(
        &repo.join("base").join("Subsystems").join("Продажи.xml"),
        &header_xml("Subsystem", "Продажи", &[("ru", "Продажи")], None),
    );
    write(
        &repo
            .join("base")
            .join("Subsystems")
            .join("Продажи")
            .join("Subsystems")
            .join("Розница.xml"),
        &header_xml(
            "Subsystem",
            "Розница",
            &[("ru", "Розница"), ("en", "Retail")],
            None,
        ),
    );
    // Заимствованная копия в расширении со своими подписями: побеждает база.
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Configuration.xml"),
        r#"<MetaDataObject><Configuration><ChildObjects><Catalog>Товары</Catalog></ChildObjects></Configuration></MetaDataObject>"#,
    );
    write(
        &repo
            .join("extensions")
            .join("EF_A")
            .join("Catalogs")
            .join("Товары.xml"),
        &header_xml(
            "Catalog",
            "Товары",
            &[("ru", "Товары расш"), ("en", "Goods ext"), ("de", "Waren")],
            Some("Adopted"),
        ),
    );
}

#[test]
fn synonym_translations_xml_full_and_incremental_converge() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    translations_stand(&repo);
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let full_of = |repo: &Path| {
        let tmp = TempDir::new().unwrap();
        let mut st = fresh_storage(&tmp);
        run_index_extras(repo, &mut st).unwrap();
        synonym_snapshot(st.conn())
    };

    let conn = storage.conn();
    assert_eq!(
        labels_of(conn, "CommonModule.ОборудованиеПовтИсп"),
        (
            Some("Подключаемое оборудование".to_string()),
            Some(r#"{"en":"TM peripherals","ru":"Подключаемое оборудование"}"#.to_string())
        ),
        "основной синоним прежний (ru), подписи — все языки"
    );
    assert_eq!(
        labels_of(conn, "Catalog.Товары"),
        (
            Some("Товары".to_string()),
            Some(r#"{"en":"Goods","ru":"Товары"}"#.to_string())
        ),
        "base-first: подписи из той же копии, что и основной синоним"
    );
    assert_eq!(
        labels_of(conn, "Subsystem.Продажи.Subsystem.Розница")
            .1
            .as_deref(),
        Some(r#"{"en":"Retail","ru":"Розница"}"#),
        "вложенная подсистема получает подписи"
    );
    let (found, _) =
        crate::tools::expand_object_criterion_matched(conn, "peripherals", None, 0, 50).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].0, "CommonModule.ОборудованиеПовтИсп");
    assert_eq!(found[0].1.tokens(), vec!["synonym:en".to_string()]);

    // Инкремент по каждому объекту даёт тот же снимок, что и полный проход.
    let catalog_ext = repo
        .join("extensions")
        .join("EF_A")
        .join("Catalogs")
        .join("Товары.xml");
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&catalog_ext), &[]).unwrap();
    assert_eq!(synonym_snapshot(storage.conn()), full_of(&repo));

    // Удаление перевода: остаётся только ru.
    let module = repo
        .join("base")
        .join("CommonModules")
        .join("ОборудованиеПовтИсп.xml");
    write(
        &module,
        &header_xml(
            "CommonModule",
            "ОборудованиеПовтИсп",
            &[("ru", "Подключаемое оборудование")],
            None,
        ),
    );
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&module), &[]).unwrap();
    assert_eq!(synonym_snapshot(storage.conn()), full_of(&repo));
    assert_eq!(
        labels_of(storage.conn(), "CommonModule.ОборудованиеПовтИсп")
            .1
            .as_deref(),
        Some(r#"{"ru":"Подключаемое оборудование"}"#)
    );
    let (found, _) =
        crate::tools::expand_object_criterion_matched(storage.conn(), "peripherals", None, 0, 50)
            .unwrap();
    assert!(found.is_empty(), "удалённый перевод больше не находится");

    // Удаление синонима целиком: и synonym, и synonyms_json — NULL в обоих путях.
    write(
        &module,
        &header_xml("CommonModule", "ОборудованиеПовтИсп", &[], None),
    );
    let nested = repo
        .join("base")
        .join("Subsystems")
        .join("Продажи")
        .join("Subsystems")
        .join("Розница.xml");
    write(
        &nested,
        &header_xml("Subsystem", "Розница", &[("ru", "Розница")], None),
    );
    run_incremental_extras(&repo, &mut storage, &[module.clone(), nested.clone()], &[]).unwrap();
    assert_eq!(synonym_snapshot(storage.conn()), full_of(&repo));
    assert_eq!(
        labels_of(storage.conn(), "CommonModule.ОборудованиеПовтИсп"),
        (None, None)
    );
}

#[test]
fn synonym_translations_edt_full_and_incremental_converge() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    edt_stand(&repo);
    let mdo = repo
        .join("src")
        .join("Catalogs")
        .join("Товары")
        .join("Товары.mdo");
    let mdo_with = |items: &[(&str, &str)]| -> String {
        let syn: String = items
            .iter()
            .map(|(k, v)| format!("<synonym><key>{k}</key><value>{v}</value></synonym>"))
            .collect();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<mdclass:Catalog \
             xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"cat\">\
             <name>Товары</name>{syn}</mdclass:Catalog>"
        )
    };
    write(
        &mdo,
        &mdo_with(&[("ru", "Товары"), ("en", "Goods"), ("de", "Waren")]),
    );
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();

    let full_of = |repo: &Path| {
        let tmp = TempDir::new().unwrap();
        let mut st = fresh_storage(&tmp);
        run_index_extras(repo, &mut st).unwrap();
        synonym_snapshot(st.conn())
    };
    assert_eq!(
        labels_of(storage.conn(), "Catalog.Товары"),
        (
            Some("Товары".to_string()),
            Some(r#"{"de":"Waren","en":"Goods","ru":"Товары"}"#.to_string())
        )
    );
    let (found, _) =
        crate::tools::expand_object_criterion_matched(storage.conn(), "good", None, 0, 50).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].1.tokens(), vec!["synonym:en".to_string()]);

    // Удаление одного перевода.
    write(&mdo, &mdo_with(&[("ru", "Товары"), ("en", "Goods")]));
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&mdo), &[]).unwrap();
    assert_eq!(synonym_snapshot(storage.conn()), full_of(&repo));
    assert_eq!(
        labels_of(storage.conn(), "Catalog.Товары").1.as_deref(),
        Some(r#"{"en":"Goods","ru":"Товары"}"#)
    );

    // Удаление всех подписей.
    write(&mdo, &mdo_with(&[]));
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&mdo), &[]).unwrap();
    assert_eq!(synonym_snapshot(storage.conn()), full_of(&repo));
    assert_eq!(labels_of(storage.conn(), "Catalog.Товары"), (None, None));
}

#[test]
fn synonym_translations_after_migrating_old_index() {
    // Индекс прежней версии: строки есть, колонки `synonyms_json` нет. Индексатор
    // при открытии зовёт миграцию (`migrate_repo_index` → `migrate_extensions`)
    // до наблюдателя, после неё инкремент и полный проход пишут подписи.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    translations_stand(&repo);
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    // Отпечаток прежнего бинарника: в него входит `EXTRAS_PHASES_VERSION`, у
    // индекса версии до #123 он другой. Без подъёма версии фаз полный проход
    // счёл бы фазы собранными и подписи не дописал бы.
    storage
        .conn()
        .execute_batch(
            "ALTER TABLE metadata_objects DROP COLUMN synonyms_json;
             UPDATE index_state SET value = '0' WHERE key = 'extras_resume_fp';",
        )
        .unwrap();
    let (found, _) =
        crate::tools::expand_object_criterion_matched(storage.conn(), "Подключаемое", None, 0, 50)
            .unwrap();
    assert_eq!(
        found.len(),
        1,
        "старая схема: поиск по основному синониму работает"
    );

    crate::schema::migrate_extensions(storage.conn()).unwrap();
    storage
        .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
        .unwrap();
    assert_eq!(
        labels_of(storage.conn(), "CommonModule.ОборудованиеПовтИсп"),
        (Some("Подключаемое оборудование".to_string()), None),
        "миграция не трогает основной синоним, подписи пусты до индексации"
    );

    let module = repo
        .join("base")
        .join("CommonModules")
        .join("ОборудованиеПовтИсп.xml");
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&module), &[]).unwrap();
    assert_eq!(
        labels_of(storage.conn(), "CommonModule.ОборудованиеПовтИсп")
            .1
            .as_deref(),
        Some(r#"{"en":"TM peripherals","ru":"Подключаемое оборудование"}"#)
    );

    run_index_extras(&repo, &mut storage).unwrap();
    let fresh = {
        let tmp = TempDir::new().unwrap();
        let mut st = fresh_storage(&tmp);
        run_index_extras(&repo, &mut st).unwrap();
        synonym_snapshot(st.conn())
    };
    assert_eq!(synonym_snapshot(storage.conn()), fresh);
}

/// Issue #137: второй проект EDT (собственный объект расширения, роль, модуль,
/// общий макет-схема) учитывается и в полном, и в инкрементальном пути;
/// объект основы не перекрывается одноимённым заимствованным; результат не
/// зависит от порядка проектов; одиночный проект — без изменений.
#[test]
fn edt_second_project_objects_rights_modules_and_dcs_are_indexed() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    edt_stand(repo);
    let ext = repo.join("extensions").join("Feature");
    edt_stand(&ext);
    // Расширение по признаку в Configuration.mdo.
    write(
        &ext.join("src")
            .join("Configuration")
            .join("Configuration.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="ext">
  <name>Фича</name>
  <configurationExtensionPurpose>AddOn</configurationExtensionPurpose>
  <namePrefix>ф_</namePrefix>
</mdclass:Configuration>"#,
    );
    // Заимствованный справочник расширения с другим синонимом.
    write(
        &ext.join("src")
            .join("Catalogs")
            .join("Товары")
            .join("Товары.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="cat2">
  <name>Товары</name>
  <synonym><key>ru</key><value>Заимствованный</value></synonym>
</mdclass:Catalog>"#,
    );
    // Собственный объект расширения с модулем.
    write(
        &ext.join("src")
            .join("Catalogs")
            .join("ф_Склады")
            .join("ф_Склады.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="wh">
  <name>ф_Склады</name>
  <synonym><key>ru</key><value>Склады</value></synonym>
</mdclass:Catalog>"#,
    );
    write(
        &ext.join("src")
            .join("Catalogs")
            .join("ф_Склады")
            .join("ObjectModule.bsl"),
        "Процедура ПриЗаписи(Отказ) КонецПроцедуры",
    );
    // Роль расширения.
    write(
        &ext.join("src")
            .join("Roles")
            .join("ф_Роль")
            .join("Rights.rights"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Rights xmlns="http://v8.1c.ru/8.2/roles" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:type="Rights">
  <setForNewObjects>false</setForNewObjects>
  <object><name>Catalog.ф_Склады</name><right><name>Read</name><value>true</value></right></object>
</Rights>"#,
    );

    let count =
        |st: &Storage, sql: &str| -> i64 { st.conn().query_row(sql, [], |r| r.get(0)).unwrap() };
    let snapshot = |st: &Storage| {
        (
            count(st, "SELECT COUNT(*) FROM metadata_objects WHERE full_name = 'Catalog.ф_Склады'"),
            st.conn()
                .query_row(
                    "SELECT synonym FROM metadata_objects WHERE full_name = 'Catalog.Товары'",
                    [],
                    |r| r.get::<_, Option<String>>(0),
                )
                .unwrap(),
            count(
                st,
                "SELECT COUNT(*) FROM role_rights WHERE role_name = 'ф_Роль' AND object_name = 'Catalog.ф_Склады'",
            ),
            count(
                st,
                "SELECT COUNT(*) FROM metadata_modules WHERE object_name = 'Catalogs.ф_Склады'",
            ),
        )
    };

    let mut storage = fresh_storage(&tmp);
    run_index_extras(repo, &mut storage).unwrap();
    // Расширение глубже основы и раньше её по имени каталога: порядок задаёт
    // владелец, а не обход.
    assert_eq!(
        edt_srcs_known(repo, storage.conn()),
        vec![repo.join("src"), ext.join("src")],
        "основа первой, расширение вторым"
    );
    let full = snapshot(&storage);
    assert_eq!(full, (1, Some("Товары".to_string()), 1, 1), "{full:?}");

    // Инкремент: правка объекта второго проекта видна и совпадает с полным.
    write(
        &ext.join("src")
            .join("Catalogs")
            .join("ф_Склады")
            .join("ф_Склады.mdo"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="wh">
  <name>ф_Склады</name>
  <synonym><key>ru</key><value>Склады новые</value></synonym>
</mdclass:Catalog>"#,
    );
    let changed = ext
        .join("src")
        .join("Catalogs")
        .join("ф_Склады")
        .join("ф_Склады.mdo");
    run_incremental_extras(repo, &mut storage, &[changed], &[]).unwrap();
    let synonym: Option<String> = storage
        .conn()
        .query_row(
            "SELECT synonym FROM metadata_objects WHERE full_name = 'Catalog.ф_Склады'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(synonym.as_deref(), Some("Склады новые"));
    let mut fresh = fresh_storage(&tmp);
    run_index_extras(repo, &mut fresh).unwrap();
    assert_eq!(snapshot(&storage), snapshot(&fresh));

    // Одноимённый модуль основы и расширения: обе строки на месте, у них разный
    // владелец — `extension_name`.
    let same_name_rows = |st: &Storage| -> Vec<(String, String)> {
        let mut stmt = st
            .conn()
            .prepare(
                "SELECT extension_name, code_path FROM metadata_modules \
                 WHERE object_name = 'Catalogs.Товары' AND module_type = 'ObjectModule' \
                 ORDER BY extension_name",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let both = vec![
        (
            String::new(),
            "src/Catalogs/Товары/ObjectModule.bsl".to_string(),
        ),
        (
            "extensions/Feature/src".to_string(),
            "extensions/Feature/src/Catalogs/Товары/ObjectModule.bsl".to_string(),
        ),
    ];
    assert_eq!(same_name_rows(&fresh), both, "полный проход");
    assert_eq!(same_name_rows(&storage), both, "после инкремента");
    // Точечная правка каждого из одноимённых модулей не снимает соседний.
    let base_module = repo
        .join("src")
        .join("Catalogs")
        .join("Товары")
        .join("ObjectModule.bsl");
    let ext_module = ext
        .join("src")
        .join("Catalogs")
        .join("Товары")
        .join("ObjectModule.bsl");
    write(
        &base_module,
        "Процедура ПередЗаписью(Отказ) Возврат; КонецПроцедуры",
    );
    write(&ext_module, "Процедура ПриЗаписи(Отказ) КонецПроцедуры");
    run_incremental_extras(repo, &mut storage, std::slice::from_ref(&base_module), &[]).unwrap();
    assert_eq!(same_name_rows(&storage), both, "правка модуля основы");
    run_incremental_extras(repo, &mut storage, std::slice::from_ref(&ext_module), &[]).unwrap();
    assert_eq!(same_name_rows(&storage), both, "правка модуля расширения");

    // Новый модуль во втором проекте точечным путём совпадает с полным.
    let new_module = ext
        .join("src")
        .join("Catalogs")
        .join("ф_Склады")
        .join("ManagerModule.bsl");
    write(&new_module, "Процедура Обработка() КонецПроцедуры");
    run_incremental_extras(repo, &mut storage, &[new_module], &[]).unwrap();
    let mut fresh = fresh_storage(&tmp);
    run_index_extras(repo, &mut fresh).unwrap();
    let modules = |st: &Storage| -> i64 {
        st.conn()
            .query_row(
                "SELECT COUNT(*) FROM metadata_modules WHERE object_name = 'Catalogs.ф_Склады'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(modules(&storage), modules(&fresh));
    assert_eq!(modules(&fresh), 2);

    // Удаление роли второго проекта инкрементом.
    let rights = ext
        .join("src")
        .join("Roles")
        .join("ф_Роль")
        .join("Rights.rights");
    std::fs::remove_file(&rights).unwrap();
    run_incremental_extras(repo, &mut storage, &[], &[rights]).unwrap();
    assert_eq!(snapshot(&storage).2, 0);

    // Удаление объекта основы инкрементом уносит только её модуль: одноимённый
    // модуль расширения остаётся, как и при полном проходе.
    let base_mdo = repo
        .join("src")
        .join("Catalogs")
        .join("Товары")
        .join("Товары.mdo");
    std::fs::remove_file(&base_mdo).unwrap();
    std::fs::remove_file(&base_module).unwrap();
    run_incremental_extras(repo, &mut storage, &[], &[base_mdo, base_module]).unwrap();
    let ext_only = vec![both[1].clone()];
    assert_eq!(
        same_name_rows(&storage),
        ext_only,
        "удаление объекта основы"
    );
    let mut fresh = fresh_storage(&tmp);
    run_index_extras(repo, &mut fresh).unwrap();
    assert_eq!(
        same_name_rows(&fresh),
        ext_only,
        "полный проход после удаления"
    );
}

/// Контроль #137: один проект EDT индексируется как прежде.
#[test]
fn edt_single_project_unchanged() {
    let tmp = TempDir::new().unwrap();
    edt_stand(tmp.path());
    assert_eq!(
        crate::xml::edt_mdo::detect_edt_srcs(tmp.path()),
        vec![tmp.path().join("src")]
    );
    let mut storage = fresh_storage(&tmp);
    run_index_extras(tmp.path(), &mut storage).unwrap();
    let n: i64 = storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM metadata_objects WHERE full_name = 'Catalog.Товары'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
}

/// #138: частичный разбор XML выгрузки отличается от пустого и полного.
/// Права с ошибкой разметки, каталог в UTF-16LE с BOM, оборванный XML основы
/// при целой копии расширения; исправление файла снимает признак; база без
/// таблицы признаков отвечает как прежде.
#[tokio::test]
async fn partial_xml_is_reported_and_cleared() {
    use code_index_core::extension::{IndexTool, ToolContext};
    use code_index_core::storage::StoragePool;
    use serde_json::{json, Value};
    use std::sync::Arc;

    const REPO: &str = "default";
    async fn run_tool(tool: &dyn IndexTool, storage: &Arc<StoragePool>, args: Value) -> Value {
        let ctx = ToolContext {
            repo: REPO,
            root_path: None,
            language: Some("bsl"),
            storage,
        };
        tool.execute(args, ctx).await["result"].clone()
    }
    use crate::tools::{GetObjectStructureTool, GetRoleRightsTool};

    fn put(path: &std::path::Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    fn utf16le(text: &str) -> Vec<u8> {
        let mut out = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            out.extend(unit.to_le_bytes());
        }
        out
    }
    fn catalog(name: &str, attrs: &[&str], belonging: &str) -> String {
        let attrs: String = attrs
            .iter()
            .enumerate()
            .map(|(i, a)| {
                format!(
                    "<Attribute uuid=\"a{i}\"><Properties><Name>{a}</Name>\
                     <Type><v8:Type>xs:string</v8:Type></Type></Properties></Attribute>\n"
                )
            })
            .collect();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <MetaDataObject xmlns:v8=\"http://v8.1c.ru/8.3/data/core\">\n\
             <Catalog uuid=\"{name}\"><Properties><Name>{name}</Name>{belonging}</Properties>\n\
             <ChildObjects>\n{attrs}</ChildObjects></Catalog></MetaDataObject>"
        )
    }
    fn rights(objects: &[&str], broken: bool) -> String {
        let mut body = String::new();
        for (i, object) in objects.iter().enumerate() {
            let close = if broken && i == 1 {
                "</valu>"
            } else {
                "</value>"
            };
            body.push_str(&format!(
                "<object><name>{object}</name><right><name>Read</name><value>true{close}</right></object>\n"
            ));
        }
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <Rights xmlns=\"http://v8.1c.ru/8.2/roles\"><setForNewObjects>false</setForNewObjects>\n{body}</Rights>"
        )
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let base = repo.join("base");
    let ext = repo.join("extensions").join("Доп");
    put(
        &base.join("Configuration.xml"),
        "<MetaDataObject><Configuration><ChildObjects><Catalog>Товары</Catalog>\
         <Catalog>Склады</Catalog><Role>Сломанная</Role><Role>Пустая</Role>\
         </ChildObjects></Configuration></MetaDataObject>"
            .as_bytes(),
    );
    put(
        &ext.join("Configuration.xml"),
        "<MetaDataObject><Configuration><ChildObjects><Catalog>Товары</Catalog>\
         </ChildObjects></Configuration></MetaDataObject>"
            .as_bytes(),
    );
    let base_goods = base.join("Catalogs").join("Товары.xml");
    let full_goods = catalog("Товары", &["Артикул", "Остаток"], "");
    // Обрыв посреди тега второго реквизита.
    let cut = full_goods.find("<Attribute uuid=\"a1\"").unwrap() + 15;
    put(&base_goods, &full_goods.as_bytes()[..cut]);
    put(
        &ext.join("Catalogs").join("Товары.xml"),
        catalog(
            "Товары",
            &["ДопПоле"],
            "<ObjectBelonging>Adopted</ObjectBelonging>",
        )
        .as_bytes(),
    );
    put(
        &base.join("Catalogs").join("Склады.xml"),
        &utf16le(&catalog("Склады", &["Адрес"], "")),
    );
    let broken_rights = base
        .join("Roles")
        .join("Сломанная")
        .join("Ext")
        .join("Rights.xml");
    put(
        &broken_rights,
        rights(&["Catalog.Товары", "Catalog.Склады"], true).as_bytes(),
    );
    put(
        &base
            .join("Roles")
            .join("Пустая")
            .join("Ext")
            .join("Rights.xml"),
        rights(&[], false).as_bytes(),
    );

    let db = tmp.path().join("test.db");
    let open = || {
        let storage = Storage::open_file(&db).unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        storage
    };
    let mut storage = open();
    run_index_extras(&repo, &mut storage).unwrap();
    let pool = StoragePool::single(storage);
    let structure = |pool: Arc<StoragePool>, name: &'static str| async move {
        run_tool(
            &GetObjectStructureTool,
            &pool,
            json!({"repo": REPO, "full_name": name}),
        )
        .await
    };
    let role_rights = |pool: Arc<StoragePool>, args: Value| async move {
        run_tool(&GetRoleRightsTool, &pool, args).await
    };
    let names = |value: &Value| -> Vec<String> {
        value["attributes"]["attributes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|f| f["name"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };

    // Оборванная основа: её прочитанная часть и поля расширения, с признаком.
    let goods = structure(pool.clone(), "Catalog.Товары").await;
    assert_eq!(names(&goods), ["Артикул", "ДопПоле"], "{goods}");
    assert_eq!(
        goods["parse_incomplete"][0]["path"], "base/Catalogs/Товары.xml",
        "{goods}"
    );
    // UTF-16LE с BOM: структура прочитана полностью, признака нет.
    let stores = structure(pool.clone(), "Catalog.Склады").await;
    assert_eq!(names(&stores), ["Адрес"], "{stores}");
    assert!(stores.get("parse_incomplete").is_none(), "{stores}");
    // Права с ошибкой разметки: права до ошибки и признак, а не пустая роль.
    let broken = role_rights(pool.clone(), json!({"repo": REPO, "role": "Сломанная"})).await;
    assert_eq!(broken["role_found"], true, "{broken}");
    assert_eq!(broken["objects"][0]["object"], "Catalog.Товары", "{broken}");
    assert_eq!(broken["objects_count"], 1, "{broken}");
    assert_eq!(
        broken["parse_incomplete"][0]["path"], "base/Roles/Сломанная/Ext/Rights.xml",
        "{broken}"
    );
    // Пустая валидная роль — без признака.
    let empty = role_rights(pool.clone(), json!({"repo": REPO, "role": "Пустая"})).await;
    assert!(empty.get("parse_incomplete").is_none(), "{empty}");
    // По объекту: права могли остаться в сломанной роли.
    let by_object = role_rights(
        pool.clone(),
        json!({"repo": REPO, "object": "Catalog.Склады"}),
    )
    .await;
    assert_eq!(by_object["roles_count"], 0, "{by_object}");
    assert_eq!(
        by_object["roles_parse_incomplete"][0]["role"], "Сломанная",
        "{by_object}"
    );

    // Исправление файлов снимает признаки инкрементом.
    drop(pool);
    put(&base_goods, full_goods.as_bytes());
    put(
        &broken_rights,
        rights(&["Catalog.Товары", "Catalog.Склады"], false).as_bytes(),
    );
    let mut storage = open();
    run_incremental_extras(
        &repo,
        &mut storage,
        &[base_goods.clone(), broken_rights.clone()],
        &[],
    )
    .unwrap();
    let pool = StoragePool::single(storage);
    let goods = structure(pool.clone(), "Catalog.Товары").await;
    assert_eq!(names(&goods), ["Артикул", "Остаток", "ДопПоле"], "{goods}");
    assert!(goods.get("parse_incomplete").is_none(), "{goods}");
    let fixed = role_rights(pool.clone(), json!({"repo": REPO, "role": "Сломанная"})).await;
    assert_eq!(fixed["objects_count"], 2, "{fixed}");
    assert!(fixed.get("parse_incomplete").is_none(), "{fixed}");
    let by_object = role_rights(
        pool.clone(),
        json!({"repo": REPO, "object": "Catalog.Склады"}),
    )
    .await;
    assert_eq!(by_object["roles_count"], 1, "{by_object}");
    assert!(
        by_object.get("roles_parse_incomplete").is_none(),
        "{by_object}"
    );

    // Нечитаемая копия (оборванная пара байтов UTF-16): признак без
    // абсолютного пути машины.
    drop(pool);
    let stores_path = base.join("Catalogs").join("Склады.xml");
    let mut odd = utf16le(&catalog("Склады", &["Адрес"], ""));
    odd.push(0x20);
    put(&stores_path, &odd);
    let mut storage = open();
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&stores_path), &[]).unwrap();
    let pool = StoragePool::single(storage);
    let stores = structure(pool.clone(), "Catalog.Склады").await;
    let message = stores["parse_incomplete"][0]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(message.contains("UTF-16LE"), "{stores}");
    assert!(!message.contains(&*repo.to_string_lossy()), "{stores}");
    drop(pool);
    put(&stores_path, &utf16le(&catalog("Склады", &["Адрес"], "")));
    let mut storage = open();
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&stores_path), &[]).unwrap();
    let pool = StoragePool::single(storage);
    assert!(structure(pool.clone(), "Catalog.Склады")
        .await
        .get("parse_incomplete")
        .is_none());

    // Повторная поломка основы инкрементом ставит признак снова.
    drop(pool);
    put(&base_goods, &full_goods.as_bytes()[..cut]);
    let mut storage = open();
    run_incremental_extras(&repo, &mut storage, std::slice::from_ref(&base_goods), &[]).unwrap();
    let pool = StoragePool::single(storage);
    let goods = structure(pool.clone(), "Catalog.Товары").await;
    assert_eq!(
        goods["parse_incomplete"][0]["path"], "base/Catalogs/Товары.xml",
        "{goods}"
    );

    // База прежней версии без таблицы признаков: ответы без ключей и ошибок.
    pool.get()
        .await
        .unwrap()
        .conn()
        .execute_batch("DROP TABLE metadata_parse_issues;")
        .unwrap();
    let goods = structure(pool.clone(), "Catalog.Товары").await;
    assert!(
        goods.get("parse_incomplete").is_none() && goods.get("error").is_none(),
        "{goods}"
    );
    let role = role_rights(pool.clone(), json!({"repo": REPO, "role": "Сломанная"})).await;
    assert!(
        role.get("parse_incomplete").is_none() && role.get("error").is_none(),
        "{role}"
    );
}

/// Оборванный `Configuration.xml`, оборванное описание подписки и пустой файл прав
/// называются в ответе. Исправление файлов снимает признаки, а новый обрыв состава
/// не убирает уже известные объекты.
#[tokio::test]
async fn damaged_listing_subscription_and_rights_are_reported() {
    use code_index_core::extension::{IndexTool, ToolContext};
    use code_index_core::storage::StoragePool;
    use serde_json::{json, Value};

    async fn ask(db: &std::path::Path, tool: &dyn IndexTool, args: Value) -> Value {
        let storage = StoragePool::single(Storage::open_file(db).unwrap());
        let ctx = ToolContext {
            repo: "default",
            root_path: None,
            language: Some("bsl"),
            storage: &storage,
        };
        tool.execute(args, ctx).await["result"].clone()
    }
    use crate::tools::{
        GetEventSubscriptionsTool, GetObjectProfileTool, GetObjectStructureTool, GetRoleRightsTool,
    };

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let put = |file: &str, text: &str| {
        let path = repo.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    };
    const LISTING: &str = "<MetaDataObject><Configuration><ChildObjects>\
        <Catalog>Склады</Catalog><Catalog>Товары</Catalog><Role>Кладовщик</Role>\
        <EventSubscription>Запись</EventSubscription></ChildObjects></Configuration></MetaDataObject>";
    const SUBSCRIPTION: &str =
        "<MetaDataObject xmlns:v8=\"urn:v8\"><EventSubscription><Properties>\
        <Name>Запись</Name><Source><v8:Type>cfg:CatalogObject.Товары</v8:Type></Source>\
        <Event>OnWrite</Event><Handler>CommonModule.Цены.ПриЗаписи</Handler></Properties>\
        </EventSubscription></MetaDataObject>";
    // Обрыв между элементами: разбор доходит до конца файла без ошибки.
    let cut = &LISTING[..LISTING.find("<Catalog>Товары").unwrap()];
    put("Configuration.xml", cut);
    put(
        "Catalogs/Товары.xml",
        "<MetaDataObject><Catalog><Properties><Name>Товары</Name></Properties></Catalog></MetaDataObject>",
    );
    let torn = &SUBSCRIPTION[..SUBSCRIPTION.find("<Handler>").unwrap()];
    put("EventSubscriptions/Запись.xml", torn);
    put("Roles/Кладовщик/Ext/Rights.xml", "");

    let db = tmp.path().join("test.db");
    let open = || {
        let storage = Storage::open_file(&db).unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        storage
    };
    run_index_extras(&repo, &mut open()).unwrap();
    // У индекса без единого файла своя подсказка, она заменила бы проверяемую.
    open()
        .conn()
        .execute(
            "INSERT INTO files (path, content_hash, language) VALUES ('Configuration.xml', 'h', 'xml')",
            [],
        )
        .unwrap();

    let goods = json!({"full_name": "Catalog.Товары"});
    for tool in [
        &GetObjectStructureTool as &dyn IndexTool,
        &GetObjectProfileTool,
    ] {
        let answer = ask(&db, tool, goods.clone()).await;
        let issue = &answer["parse_incomplete"][0];
        assert_eq!(issue["path"], "Configuration.xml", "{answer}");
        let message = issue["message"].as_str().unwrap_or_default();
        assert!(message.contains("оборван"), "{answer}");
        let hint = answer["hint"].as_str().unwrap_or_default();
        assert!(hint.contains("parse_incomplete"), "{answer}");
    }
    // Прочитанный объект отвечает без признака.
    let stores = json!({"full_name": "Catalog.Склады"});
    let answer = ask(&db, &GetObjectStructureTool, stores).await;
    assert!(answer.get("parse_incomplete").is_none(), "{answer}");

    let source = json!({"source": "Catalog.Товары"});
    let answer = ask(&db, &GetEventSubscriptionsTool, source.clone()).await;
    assert_eq!(answer["complete"], false, "{answer}");
    let warnings = answer["warnings"].to_string();
    assert!(
        warnings.contains("subscription_incomplete: EventSubscriptions/Запись.xml"),
        "{answer}"
    );
    let role = json!({"role": "Кладовщик"});
    let answer = ask(&db, &GetRoleRightsTool, role.clone()).await;
    assert_eq!(
        answer["parse_incomplete"][0]["message"], "файл прав пуст",
        "{answer}"
    );

    let fixed = [
        put("Configuration.xml", LISTING),
        put("EventSubscriptions/Запись.xml", SUBSCRIPTION),
        put(
            "Roles/Кладовщик/Ext/Rights.xml",
            "<Rights><object><name>Catalog.Товары</name><right><name>Read</name>\
             <value>true</value></right></object></Rights>",
        ),
    ];
    run_incremental_extras(&repo, &mut open(), &fixed, &[]).unwrap();
    let answer = ask(&db, &GetObjectStructureTool, goods.clone()).await;
    assert_eq!(answer["name"], "Товары", "{answer}");
    let answer = ask(&db, &GetEventSubscriptionsTool, source).await;
    assert_eq!(answer["total"], 1, "{answer}");
    assert!(
        !answer["warnings"]
            .to_string()
            .contains("subscription_incomplete"),
        "{answer}"
    );
    let answer = ask(&db, &GetRoleRightsTool, role).await;
    assert_eq!(answer["objects_count"], 1, "{answer}");
    assert!(answer.get("parse_incomplete").is_none(), "{answer}");

    let torn = put("Configuration.xml", cut);
    run_incremental_extras(&repo, &mut open(), &[torn], &[]).unwrap();
    let answer = ask(&db, &GetObjectStructureTool, goods).await;
    assert_eq!(answer["name"], "Товары", "{answer}");
    let answer = ask(
        &db,
        &GetObjectStructureTool,
        json!({"full_name": "Catalog.Новый"}),
    )
    .await;
    assert_eq!(
        answer["parse_incomplete"][0]["path"], "Configuration.xml",
        "{answer}"
    );
}

/// Состав плана обмена (`Ext/Content.xml`) и запросы схем компоновки
/// (`Templates/…`) описаны в своих файлах: правка XML самого объекта их связей
/// не стирает.
#[test]
fn object_xml_edit_keeps_links_described_in_other_files() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("Configuration.xml"),
        "<MetaDataObject><Configuration><ChildObjects><ExchangePlan>Обмен</ExchangePlan>\
         <Report>Отчет</Report></ChildObjects></Configuration></MetaDataObject>",
    );
    write(
        &repo.join("ExchangePlans/Обмен/Ext/Content.xml"),
        "<ExchangePlanContent><Item><Metadata>Catalog.Товары</Metadata>\
         <AutoRecord>Deny</AutoRecord></Item></ExchangePlanContent>",
    );
    write(
        &repo.join("Reports/Отчет/Templates/Схема.xml"),
        "<MetaDataObject><Template><Properties><Name>Схема</Name>\
         <TemplateType>DataCompositionSchema</TemplateType></Properties></Template></MetaDataObject>",
    );
    write(
        &repo.join("Reports/Отчет/Templates/Схема/Ext/Template.xml"),
        DCS_WITH_QUERY,
    );
    let objects = [
        (
            repo.join("ExchangePlans/Обмен.xml"),
            "ExchangePlan",
            "Обмен",
        ),
        (repo.join("Reports/Отчет.xml"), "Report", "Отчет"),
    ];
    let edit = |comment: &str| {
        for (path, kind, name) in &objects {
            write(
                path,
                &format!(
                    "<MetaDataObject><{kind}><Properties><Name>{name}</Name>\
                     <Comment>{comment}</Comment></Properties></{kind}></MetaDataObject>"
                ),
            );
        }
    };
    edit("");
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    edit("правка");
    run_incremental_extras(&repo, &mut storage, &objects.map(|(path, ..)| path), &[]).unwrap();
    let updated = snapshot_dl(storage.conn());

    run_index_extras(&repo, &mut storage).unwrap();
    let full = snapshot_dl(storage.conn());
    for kind in ["exchange_plan_content", "dcs_query"] {
        assert!(full.iter().any(|link| link.3 == kind), "{kind}: {full:?}");
    }
    assert_eq!(updated, full);
}

/// Пересборка объекта по описи выгрузки не стирает состав подсистем, определяемых
/// типов и функциональных опций: его пишет другой проход.
#[test]
fn dump_info_reconcile_keeps_configuration_links() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    write(
        &repo.join("Configuration.xml"),
        "<MetaDataObject><Configuration><ChildObjects><Subsystem>Склад</Subsystem>\
         <DefinedType>Владелец</DefinedType><FunctionalOption>Учет</FunctionalOption>\
         </ChildObjects></Configuration></MetaDataObject>",
    );
    write(
        &repo.join("Subsystems/Склад.xml"),
        "<MetaDataObject xmlns:xr=\"x\"><Subsystem><Properties><Name>Склад</Name><Content>\
         <xr:Item>Catalog.Товары</xr:Item></Content></Properties></Subsystem></MetaDataObject>",
    );
    write(
        &repo.join("DefinedTypes/Владелец.xml"),
        "<MetaDataObject xmlns:v8=\"v\"><DefinedType><Properties><Name>Владелец</Name>\
         <Type><v8:Type>cfg:CatalogRef.Товары</v8:Type></Type></Properties></DefinedType></MetaDataObject>",
    );
    write(
        &repo.join("FunctionalOptions/Учет.xml"),
        "<MetaDataObject xmlns:xr=\"x\"><FunctionalOption><Properties><Name>Учет</Name>\
         <Location>Constant.Учет</Location><Content><xr:Object>Catalog.Товары</xr:Object></Content>\
         </Properties></FunctionalOption></MetaDataObject>",
    );
    let dump = repo.join("ConfigDumpInfo.xml");
    let rows = [
        "Subsystem.Склад",
        "DefinedType.Владелец",
        "FunctionalOption.Учет",
    ]
    .map(|name| format!("<Metadata name=\"{name}\" id=\"{name}\" configVersion=\"1\"/>"))
    .concat();
    write(
        &dump,
        &format!("<ConfigDumpInfo><ConfigVersions>{rows}</ConfigVersions></ConfigDumpInfo>"),
    );
    let mut storage = fresh_storage(&tmp);
    run_index_extras(&repo, &mut storage).unwrap();
    let full = snapshot_dl(storage.conn());
    // Объекты числятся за другой областью: из описи этой они уходят, сами остаются.
    storage
        .conn()
        .execute("UPDATE metadata_objects SET sub_config = 'основа'", [])
        .unwrap();

    write(
        &dump,
        "<ConfigDumpInfo><ConfigVersions></ConfigVersions></ConfigDumpInfo>",
    );
    run_incremental_extras(&repo, &mut storage, &[dump], &[]).unwrap();
    for kind in [
        "subsystem_content",
        "defined_type_content",
        "functional_option_location",
        "functional_option_content",
    ] {
        assert!(full.iter().any(|link| link.3 == kind), "{kind}: {full:?}");
    }
    assert_eq!(snapshot_dl(storage.conn()), full);
}

/// Встроенный язык регистр не различает: граф одного и того же кода, записанного
/// другим регистром, тот же (#234). `add` на JavaScript остаётся отдельным именем.
#[test]
fn call_graph_does_not_depend_on_name_case() {
    const MANAGER: &str = "Catalogs/Товары/Ext/ManagerModule.bsl";
    const COMMON: &str = "CommonModules/Общий/Ext/Module.bsl";
    let graph = |up: bool| {
        let case = |name: &str| {
            if up {
                name.to_uppercase()
            } else {
                name.to_string()
            }
        };
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let mut st = fresh_storage(&tmp);
        {
            let conn = st.conn();
            let object = ensure_file(conn, TEST_OBJ);
            set_func(conn, object, "Метод", "() Экспорт");
            let manager = ensure_file(conn, MANAGER);
            set_func(conn, manager, "Найти", "() Экспорт");
            let common = ensure_file(conn, COMMON);
            set_func(conn, common, "Число", "() Экспорт");
            let form = ensure_file(conn, TEST_FORM);
            set_func_doc(
                conn,
                form,
                "Клиент",
                "()",
                &format!("procedure {}", case("&НаКлиенте")),
            );
            let calls = [
                ("Сервер", case("Справочники.Товары.Найти")),
                ("Сервер", case("Справочники.Товары.ПустаяСсылка")),
                ("Сервер", case("ОбработкаОбъект.Метод")),
                ("Клиент", case("ОбработкаОбъект.Метод")),
                ("Сервер", case("Общий.НетТакого")),
                ("Сервер", case("Таблица.Колонка")),
                ("Сервер", case("ЗаполнитьЗначенияСвойств")),
                ("Сервер", case("ОписаниеТипов")),
                ("Сервер", case("Число")),
                ("Сервер", case("ТекущаяДата")),
            ];
            let calls: Vec<(&str, &str)> = calls.iter().map(|(a, b)| (*a, b.as_str())).collect();
            set_calls(conn, form, &calls);
            conn.execute(
                "INSERT INTO files (path, content_hash, language) VALUES ('web/a.js', 'h', 'javascript')",
                [],
            )
            .unwrap();
            let script = conn.last_insert_rowid();
            set_calls(conn, script, &[("run", "add"), ("run", "Add")]);
        }
        run_index_extras(&repo, &mut st).unwrap();
        let conn = st.conn();
        let mut stmt = conn
            .prepare(
                "SELECT caller_proc_key, callee_proc_name, IFNULL(callee_proc_key, ''), call_type \
                 FROM proc_call_graph",
            )
            .unwrap();
        let mut edges: Vec<[String; 4]> = stmt
            .query_map([], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for edge in edges.iter_mut().filter(|e| !e[0].contains("a.js")) {
            edge[1] = edge[1].to_lowercase();
        }
        edges.sort();
        edges
    };
    let edges = graph(false);
    let text = format!("{edges:?}");
    assert!(text.contains(&format!("{MANAGER}::Найти")), "{text}");
    assert!(
        text.contains("\"add\"") && !text.contains("\"Add\""),
        "{text}"
    );
    assert_eq!(graph(true), edges);
}
