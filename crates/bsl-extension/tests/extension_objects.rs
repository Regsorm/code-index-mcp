//! Объекты и реквизиты расширений в выгрузке Конфигуратора (#140, #141):
//! от файлов на диске через индексатор до ответа `get_object_structure`.

use std::path::Path;
use std::sync::Arc;

use bsl_extension::{
    index_extras::run_index_extras, schema::SCHEMA_EXTENSIONS, tools::GetObjectStructureTool,
};
use code_index_core::extension::{IndexTool, ToolContext};
use code_index_core::indexer::Indexer;
use code_index_core::storage::{Storage, StoragePool};
use serde_json::{json, Value};
use tempfile::TempDir;

fn write(root: &Path, path: &str, body: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">{body}</MetaDataObject>"#
        ),
    )
    .unwrap();
}

fn field(tag: &str, name: &str, label: &str, xml_type: &str) -> String {
    format!(
        "<{tag}><Properties><Name>{name}</Name><Synonym><v8:item><v8:lang>ru</v8:lang>\
         <v8:content>{label}</v8:content></v8:item></Synonym>\
         <Type><v8:Type>{xml_type}</v8:Type></Type></Properties></{tag}>"
    )
}

fn table(name: &str, label: &str, fields: &str) -> String {
    format!(
        "<TabularSection><Properties><Name>{name}</Name><Synonym><v8:item><v8:lang>ru</v8:lang>\
         <v8:content>{label}</v8:content></v8:item></Synonym></Properties>\
         <ChildObjects>{fields}</ChildObjects></TabularSection>"
    )
}

fn index(root: &Path) -> Arc<StoragePool> {
    let mut storage = Storage::open_in_memory().unwrap();
    storage.apply_schema_extensions(SCHEMA_EXTENSIONS).unwrap();
    Indexer::new(&mut storage)
        .full_reindex(root, false)
        .unwrap();
    run_index_extras(root, &mut storage).unwrap();
    StoragePool::single(storage)
}

async fn structure(pool: &Arc<StoragePool>, root: &Path, args: Value) -> Value {
    GetObjectStructureTool
        .execute(
            args,
            ToolContext {
                repo: "default",
                root_path: Some(root),
                language: Some("bsl"),
                storage: pool,
            },
        )
        .await
}

const EXTENSION: &str = "<Configuration><Properties><ObjectBelonging>Adopted</ObjectBelonging>\
     <Name>Доработка</Name>\
     <ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose></Properties>";

#[tokio::test]
async fn own_extension_object_without_belonging_tag() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let defined = |name: &str| {
        format!(
            "<DefinedType><Properties><Name>{name}</Name>\
             <Type><v8:Type>xs:string</v8:Type></Type></Properties></DefinedType>"
        )
    };
    write(
        root,
        "base/Configuration.xml",
        "<Configuration><Properties><Name>Торговля</Name></Properties><ChildObjects>\
         <DefinedType>ВладелецКода</DefinedType></ChildObjects></Configuration>",
    );
    write(
        root,
        "base/DefinedTypes/ВладелецКода.xml",
        &defined("ВладелецКода"),
    );
    write(
        root,
        "extensions/Доработка/Configuration.xml",
        &format!(
            "{EXTENSION}<ChildObjects><DefinedType>ВладелецЦены</DefinedType>\
             </ChildObjects></Configuration>"
        ),
    );
    write(
        root,
        "extensions/Доработка/DefinedTypes/ВладелецЦены.xml",
        &defined("ВладелецЦены"),
    );
    let pool = index(root);
    for (name, path) in [
        (
            "ВладелецЦены",
            "extensions/Доработка/DefinedTypes/ВладелецЦены.xml",
        ),
        ("ВладелецКода", "base/DefinedTypes/ВладелецКода.xml"),
    ] {
        let raw = structure(
            &pool,
            root,
            json!({"full_name": format!("DefinedType.{name}"), "include_xml": true}),
        )
        .await;
        let result = &raw["result"];
        assert_eq!(
            result["attributes"]["value_types_xml"],
            json!(["xs:string"]),
            "{raw}"
        );
        assert_eq!(result["descriptor_freshness"]["path"], path);
        assert!(result.get("xml_warning").is_none(), "{raw}");
    }
}

#[tokio::test]
async fn xml_details_cover_fields_added_by_extensions() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let catalog = |belonging: &str, label: &str, children: &str| {
        format!(
            "<Catalog><Properties>{belonging}<Name>Товары</Name><Synonym><v8:item>\
             <v8:lang>ru</v8:lang><v8:content>{label}</v8:content></v8:item></Synonym>\
             </Properties><ChildObjects>{children}</ChildObjects></Catalog>"
        )
    };
    let adopted = "<ObjectBelonging>Adopted</ObjectBelonging>";
    let listing = "<ChildObjects><Catalog>Товары</Catalog></ChildObjects></Configuration>";
    write(
        root,
        "base/Configuration.xml",
        &format!("<Configuration><Properties><Name>Торговля</Name></Properties>{listing}"),
    );
    write(
        root,
        "base/Catalogs/Товары.xml",
        &catalog(
            "",
            "Товары",
            &(field("Attribute", "Артикул", "Артикул", "xs:string")
                + &table(
                    "Цены",
                    "Цены",
                    &field("Attribute", "Цена", "Цена", "xs:decimal"),
                )),
        ),
    );
    // Два расширения: заимствованный «Артикул» с другим типом не перекрывает
    // основу, а реквизит, добавленный обоими, берётся из первого по имени.
    for (name, extra_type) in [("А_Первое", "xs:boolean"), ("Б_Второе", "xs:string")]
    {
        write(
            root,
            &format!("extensions/{name}/Configuration.xml"),
            &format!("{EXTENSION}{listing}"),
        );
        write(
            root,
            &format!("extensions/{name}/Catalogs/Товары.xml"),
            &catalog(
                adopted,
                "Чужая подпись",
                &(field("Attribute", "Артикул", "Чужой", "xs:decimal")
                    + &field("Attribute", "СкидкаРазрешена", name, extra_type)
                    + &field("Attribute", &format!("Свой{name}"), name, extra_type)
                    + &table(
                        "Цены",
                        "Чужие цены",
                        &field("Attribute", "Скидка", "Скидка", "xs:decimal"),
                    )
                    + &table(
                        "Акции",
                        "Акции магазина",
                        &field("Attribute", "Акция", "Акция", "xs:string"),
                    )),
            ),
        );
    }
    let pool = index(root);
    let raw = structure(
        &pool,
        root,
        json!({"full_name": "Catalog.Товары", "include_xml": true}),
    )
    .await;
    let result = &raw["result"];
    assert!(result.get("xml_warning").is_none(), "{raw}");
    assert_eq!(result["synonyms_xml"], json!({"ru": "Товары"}));
    let attrs = &result["attributes"];
    assert_eq!(
        attrs["attributes"],
        json!([
            {"name": "Артикул", "type": "Строка", "type_xml": "xs:string",
             "synonyms_xml": {"ru": "Артикул"}},
            {"name": "СкидкаРазрешена", "type": "Булево", "type_xml": "xs:boolean",
             "synonym": "А_Первое", "synonyms_xml": {"ru": "А_Первое"}},
            {"name": "СвойА_Первое", "type": "Булево", "type_xml": "xs:boolean",
             "synonym": "А_Первое", "synonyms_xml": {"ru": "А_Первое"}},
            {"name": "СвойБ_Второе", "type": "Строка", "type_xml": "xs:string",
             "synonym": "Б_Второе", "synonyms_xml": {"ru": "Б_Второе"}}
        ])
    );
    let tables = &attrs["tabular_sections"];
    assert_eq!(tables[0]["synonym"], "Цены");
    assert_eq!(tables[0]["attributes"][1]["type_xml"], "xs:decimal");
    assert_eq!(tables[1]["synonym"], "Акции магазина");
    assert_eq!(tables[1]["attributes"][0]["type_xml"], "xs:string");
    let sources = [
        "base/Catalogs/Товары.xml",
        "extensions/А_Первое/Catalogs/Товары.xml",
        "extensions/Б_Второе/Catalogs/Товары.xml",
    ];
    assert_eq!(result["descriptor_freshness"]["path"], sources[0]);
    assert!(result["descriptor_freshness"].get("other_paths").is_none());
    assert_eq!(raw["_meta"]["dependent_files"], json!(sources));

    let batch = structure(
        &pool,
        root,
        json!({"full_names": ["Catalog.Товары", "Catalog.Нет"], "include_xml": true}),
    )
    .await;
    assert_eq!(batch["_meta"]["dependent_files"], json!(sources));

    // Описания расширений нет в индексе — неполнота названа, а не скрыта.
    {
        let storage = pool.get().await.unwrap();
        storage
            .conn()
            .execute(
                "DELETE FROM files WHERE path LIKE 'extensions/%/Catalogs/%'",
                [],
            )
            .unwrap();
    }
    let raw = structure(
        &pool,
        root,
        json!({"full_name": "Catalog.Товары", "include_xml": true, "sections": ["attributes"]}),
    )
    .await;
    assert_eq!(
        raw["result"]["xml_warning"],
        "no XML details for fields: СкидкаРазрешена, СвойА_Первое, СвойБ_Второе",
        "{raw}"
    );
}
