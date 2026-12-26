//! Ответы инструментов на выгрузке, построенной с диска: карта проведения (#169),
//! имя объекта без типа и права роли на один объект (#170), порядок `search_terms` (#182).

use bsl_extension::{
    index_extras::run_index_extras,
    schema::SCHEMA_EXTENSIONS,
    tools::{GetRegisterWritersTool, GetRoleRightsTool, PostingMapTool, SearchTermsTool},
};
use code_index_core::extension::{IndexTool, ToolContext};
use code_index_core::indexer::Indexer;
use code_index_core::storage::{Storage, StoragePool};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;

fn index(files: &[(&str, String)]) -> (TempDir, Arc<StoragePool>) {
    let tmp = TempDir::new().unwrap();
    for (path, body) in files {
        let path = tmp.path().join("repo").join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    let root = tmp.path().join("repo");
    let mut storage = Storage::open_file(&tmp.path().join("index.db")).unwrap();
    storage.apply_schema_extensions(SCHEMA_EXTENSIONS).unwrap();
    Indexer::new(&mut storage)
        .full_reindex(&root, false)
        .unwrap();
    run_index_extras(&root, &mut storage).unwrap();
    storage
        .set_data_version(Storage::INDEX_DATA_VERSION)
        .unwrap();
    (tmp, StoragePool::single(storage))
}

async fn ask(tool: &dyn IndexTool, storage: &Arc<StoragePool>, args: Value) -> Value {
    let ctx = ToolContext {
        repo: "default",
        root_path: None,
        language: Some("bsl"),
        storage,
    };
    tool.execute(args, ctx).await["result"].clone()
}

fn object(kind: &str, name: &str, props: &str) -> String {
    format!(
        "<MetaDataObject xmlns:xr=\"x\"><{kind} uuid=\"{name}\"><Properties><Name>{name}</Name>{props}\
         </Properties></{kind}></MetaDataObject>"
    )
}

const REGISTERS: [&str; 5] = ["Sales", "Stock", "Costs", "Bonus", "Debts"];

/// Документ `Order` с пятью регистрами; `manager` — модуль менеджера.
fn posting(manager: &str) -> Vec<(&'static str, String)> {
    let list: String = REGISTERS
        .iter()
        .map(|r| format!("<AccumulationRegister>{r}</AccumulationRegister>"))
        .collect();
    let records: String = REGISTERS
        .iter()
        .map(|r| format!("<xr:Item>AccumulationRegister.{r}</xr:Item>"))
        .collect();
    vec![
        (
            "Configuration.xml",
            format!(
                "<MetaDataObject><Configuration><ChildObjects>{list}<Document>Order</Document>\
                 <CommonModule>OrderPosting</CommonModule></ChildObjects></Configuration></MetaDataObject>"
            ),
        ),
        (
            "Documents/Order.xml",
            object(
                "Document",
                "Order",
                &format!("<RegisterRecords>{records}</RegisterRecords>"),
            ),
        ),
        (
            "Documents/Order/Ext/ObjectModule.bsl",
            "Procedure Posting(Cancel, PostingMode)\n\
             \tRegisterRecords.Sales.Write = True;\n\
             \tNewRecord = RegisterRecords.Sales.Add();\n\
             \tDocuments.Order.WriteCosts(RegisterRecords);\n\
             \tOrderPosting.WriteBonus(RegisterRecords);\n\
             EndProcedure\n"
                .to_string(),
        ),
        ("Documents/Order/Ext/ManagerModule.bsl", manager.to_string()),
        (
            "CommonModules/OrderPosting.xml",
            object("CommonModule", "OrderPosting", "<Server>true</Server>"),
        ),
        (
            "CommonModules/OrderPosting/Ext/Module.bsl",
            "Procedure WriteBonus(RegisterRecords) Export\n\
             \tNewRecord = RegisterRecords.Bonus.Add();\n\
             EndProcedure\n"
                .to_string(),
        ),
    ]
}

/// Записи одного регистра: `(процедура, строка, член)`.
fn writes_of(map: &Value, register: &str) -> Vec<(String, i64, String)> {
    let full = format!("AccumulationRegister.{register}");
    map["writes"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["register"] == full)
        .map(|row| {
            (
                row["procedure"].as_str().unwrap().to_string(),
                row["line"].as_i64().unwrap(),
                row["member"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// #169, случай 1: набор движений лежит в переменной.
#[tokio::test]
async fn record_set_in_a_variable_is_a_write() {
    let (_tmp, storage) = index(&posting(
        "Procedure WriteCosts(RegisterRecords) Export\n\
         \t// RecordSet = RegisterRecords.Debts;\n\
         \tRecordSet = RegisterRecords.Costs;\n\
         \tRecordSet.Write = True;\n\
         \tNewRecord = RecordSet.Add();\n\
         EndProcedure\n",
    ));
    let map = ask(
        &PostingMapTool,
        &storage,
        json!({"object": "Document.Order"}),
    )
    .await;
    assert_eq!(
        writes_of(&map, "Costs"),
        [("WriteCosts".to_string(), 5, "Add".to_string())]
    );
    assert_eq!(
        map["registers_without_code"],
        json!(["AccumulationRegister.Debts", "AccumulationRegister.Stock"])
    );
    assert_eq!(map["writes"]["complete"], true);
    assert_eq!(map["warnings"], json!([]));
}

/// Набор ушёл в другую процедуру: регистр не назван оставшимся без кода, а ответ —
/// полным.
#[tokio::test]
async fn record_set_passed_on_makes_the_answer_incomplete() {
    let (_tmp, storage) = index(&posting(
        "Procedure WriteCosts(RegisterRecords) Export\n\
         \tRecordSet = RegisterRecords.Costs;\n\
         \tFill(RecordSet);\n\
         \tFill(RegisterRecords.Stock);\n\
         \tFor Each Row In RegisterRecords.Debts Do\n\
         \tEndDo;\n\
         EndProcedure\n",
    ));
    let map = ask(
        &PostingMapTool,
        &storage,
        json!({"object": "Document.Order"}),
    )
    .await;
    assert_eq!(
        map["registers_without_code"],
        json!(["AccumulationRegister.Debts"])
    );
    assert_eq!(map["registers_without_code_complete"], true);
    assert_eq!(map["writes"]["complete"], false);
    let warnings = map["warnings"].to_string();
    for expected in ["Costs", "Stock", "WriteCosts"] {
        assert!(warnings.contains(expected), "{expected}: {warnings}");
    }
    assert!(!warnings.contains("Debts"), "{warnings}");
}

/// #169, случай 2: запись из процедуры достижимого файла, которую проведение не
/// вызывает, отмечена.
#[tokio::test]
async fn write_outside_the_posting_path_is_marked() {
    let (_tmp, storage) = index(&posting(
        "Procedure WriteCosts(RegisterRecords) Export\n\
         \tRegisterRecords.Costs.Add();\n\
         EndProcedure\n\
         Procedure WriteDebts(RegisterRecords) Export\n\
         \tRegisterRecords.Debts.Add();\n\
         EndProcedure\n",
    ));
    for args in [
        json!({"object": "Document.Order"}),
        json!({"object": "Document.Order", "writes_offset": 0}),
    ] {
        let map = ask(&PostingMapTool, &storage, args).await;
        let marks: Vec<(&str, Option<bool>)> = map["writes"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["procedure"].as_str().unwrap(),
                    row.get("reached").and_then(Value::as_bool),
                )
            })
            .collect();
        assert_eq!(marks.len(), 4, "{map}");
        for (procedure, mark) in marks {
            let expected = (procedure == "WriteDebts").then_some(false);
            assert_eq!(mark, expected, "{procedure}");
        }
    }
}

/// Переменная получает другой набор: каждая запись относится к своему регистру.
#[tokio::test]
async fn reassigned_variable_follows_the_last_record_set() {
    let (_tmp, storage) = index(&posting(
        "Procedure WriteCosts(RegisterRecords) Export\n\
         \tSet = RegisterRecords.Costs; Set.Load(Table);\n\
         \tSet = RegisterRecords.Stock;\n\
         \tSET.write();\n\
         \tSet = New Array;\n\
         \tSet.Add(1);\n\
         EndProcedure\n",
    ));
    let map = ask(
        &PostingMapTool,
        &storage,
        json!({"object": "Document.Order"}),
    )
    .await;
    let row = |line, member: &str| ("WriteCosts".to_string(), line, member.to_string());
    assert_eq!(writes_of(&map, "Costs"), [row(2, "Load")]);
    assert_eq!(writes_of(&map, "Stock"), [row(4, "write")]);
    assert_eq!(map["writes"]["complete"], true);
}

/// #170, п. 2: имя без типа находит объект, если он один, иначе объекты с этим
/// именем стоят в подсказке первыми.
#[tokio::test]
async fn object_name_without_type() {
    let mut files = posting("");
    files[0].1 = files[0].1.replace(
        "<Document>Order</Document>",
        "<Document>Order</Document><Catalog>Stock</Catalog><Catalog>StockA</Catalog>",
    );
    let (_tmp, storage) = index(&files);
    let one = ask(
        &GetRegisterWritersTool,
        &storage,
        json!({"object": "sales"}),
    )
    .await;
    assert_eq!(one["found"], true, "{one}");
    assert_eq!(one["object"], "AccumulationRegister.Sales");
    assert_eq!(one["writers"], json!(["Document.Order"]));

    let many = ask(
        &GetRegisterWritersTool,
        &storage,
        json!({"object": "Stock"}),
    )
    .await;
    assert_eq!(many["found"], false);
    assert_eq!(
        many["did_you_mean"].as_array().unwrap()[..2],
        [json!("AccumulationRegister.Stock"), json!("Catalog.Stock")]
    );
    let hint = many["hint"].as_str().unwrap();
    assert!(hint.contains("без типа"), "{hint}");

    // Тип указан неверно: то же имя с настоящим типом — первая подсказка.
    let wrong = ask(
        &GetRegisterWritersTool,
        &storage,
        json!({"object": "InformationRegister.Sales"}),
    )
    .await;
    assert_eq!(wrong["did_you_mean"][0], "AccumulationRegister.Sales");
}

/// #170, п. 5: роль и объект заданы вместе — в `objects` только этот объект и его
/// подчинённые, постранично и без страниц.
#[tokio::test]
async fn role_rights_are_filtered_by_object() {
    let right = |name: &str, value: bool| {
        format!("<object><name>{name}</name><right><name>Read</name><value>{value}</value></right></object>")
    };
    let rights = format!(
        "<Rights>{}{}{}{}</Rights>",
        right("Catalog.Stock", true),
        right("Catalog.Stock.Attribute.Price", false),
        right("Catalog.StockA", true),
        right("AccumulationRegister.Bonus", true)
    );
    let (_tmp, storage) = index(&[
        (
            "Configuration.xml",
            "<MetaDataObject><Configuration><ChildObjects><Role>Clerk</Role><Catalog>Stock</Catalog>\
             <Catalog>StockA</Catalog></ChildObjects></Configuration></MetaDataObject>"
                .to_string(),
        ),
        ("Roles/Clerk.xml", object("Role", "Clerk", "")),
        ("Roles/Clerk/Ext/Rights.xml", rights),
    ]);
    let names = |answer: &Value| -> Vec<String> {
        answer["objects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["object"].as_str().unwrap().to_string())
            .collect()
    };
    let all = ask(&GetRoleRightsTool, &storage, json!({"role": "Clerk"})).await;
    assert_eq!(all["objects_count"], 3, "{all}");

    let one = ask(
        &GetRoleRightsTool,
        &storage,
        json!({"role": "Clerk", "object": "Справочник.Stock"}),
    )
    .await;
    assert_eq!(names(&one), ["Catalog.Stock"], "{one}");
    assert_eq!(one["role_explicit_denials"].as_array().unwrap().len(), 1);

    let page = ask(
        &GetRoleRightsTool,
        &storage,
        json!({"role": "Clerk", "object": "Catalog.Stock", "limit": 10}),
    )
    .await;
    assert_eq!(
        names(&page),
        ["Catalog.Stock", "Catalog.Stock.Attribute.Price"]
    );
    assert_eq!(page["objects_has_more"], false);

    let missing = ask(
        &GetRoleRightsTool,
        &storage,
        json!({"role": "Clerk", "object": "Catalog.Missing", "limit": 1}),
    )
    .await;
    assert_eq!(missing["object_found"], false);
    assert_eq!(missing["objects"], json!([]));
    assert_eq!(missing["role_found"], true);
}

/// #182: процедура с подробным комментарием не уходит ниже процедур, у которых слов
/// запроса в имени не больше. #178: слово ищется подстрокой, как сказано в описании.
#[tokio::test]
async fn search_terms_prefers_words_in_the_name() {
    let empty = |name: &str| format!("Процедура {name}() Экспорт\nКонецПроцедуры\n\n");
    let comment = "// Отправляет письмо получателю через учётную запись, заданную в настройках.\n\
         // Поддерживает вложения, важность и уведомление о прочтении.\n\
         // Получатель - Строка - адрес получателя, Тема - Строка - тема сообщения.\n";
    let (_dir, storage) = index(&[
        (
            "Configuration.xml",
            "<MetaDataObject><Configuration><ChildObjects><CommonModule>Почта</CommonModule>\
             <CommonModule>ПочтаСлужебный</CommonModule></ChildObjects></Configuration></MetaDataObject>"
                .to_string(),
        ),
        ("CommonModules/Почта.xml", object("CommonModule", "Почта", "")),
        (
            "CommonModules/ПочтаСлужебный.xml",
            object("CommonModule", "ПочтаСлужебный", ""),
        ),
        (
            "CommonModules/Почта/Ext/Module.bsl",
            format!("\u{feff}{comment}{}", empty("ОтправитьПисьмо")),
        ),
        (
            "CommonModules/ПочтаСлужебный/Ext/Module.bsl",
            ["ОтправитьПисьмо", "ОтправитьПисьмоПовторно", "ПодготовитьПисьмо"]
                .map(empty)
                .concat(),
        ),
    ]);
    let names = |query: &'static str, limit: u32| {
        let storage = &storage;
        async move {
            let args = json!({"repo": "default", "query": query, "limit": limit});
            let answer = ask(&SearchTermsTool, storage, args).await;
            let rows = answer["results"].as_array().unwrap();
            rows.iter()
                .map(|r| {
                    r["proc_key"]
                        .as_str()
                        .unwrap()
                        .replace("/Ext/Module.bsl", "")
                })
                .collect::<Vec<_>>()
        }
    };
    let mut first = names("отправить письмо", 2).await;
    first.sort();
    assert_eq!(
        first,
        [
            "CommonModules/Почта::ОтправитьПисьмо",
            "CommonModules/ПочтаСлужебный::ОтправитьПисьмо"
        ]
    );
    assert_eq!(names("отправить письмо", 20).await.len(), 4);
    // Первая строка комментария после метки порядка байтов (#184).
    assert_eq!(names("получателю", 20).await.len(), 1);
    assert_eq!(names("отправ", 20).await.len(), 3);
    assert!(names("отправка", 20).await.is_empty());
}

/// При равных оценках порядок не зависит от номеров строк: их раздаёт порядок, в котором
/// потоки закончили разбор, и после перестройки того же индекса он другой.
#[tokio::test]
async fn search_terms_orders_equal_scores_by_key() {
    let modules = ["Альфа", "Бета", "Гамма", "Дельта"];
    let children: String = modules
        .iter()
        .map(|m| format!("<CommonModule>{m}</CommonModule>"))
        .collect();
    let mut files = vec![(
        "Configuration.xml".to_string(),
        format!(
            "<MetaDataObject><Configuration><ChildObjects>{children}</ChildObjects>\
             </Configuration></MetaDataObject>"
        ),
    )];
    for m in modules {
        files.push((
            format!("CommonModules/{m}/Ext/Module.bsl"),
            "Процедура НапечататьЧек() Экспорт\nКонецПроцедуры\n".to_string(),
        ));
    }
    let files: Vec<(&str, String)> = files.iter().map(|(p, b)| (p.as_str(), b.clone())).collect();
    let (_dir, storage) = index(&files);
    let renumber = |order: &'static str| {
        let storage = &storage;
        async move {
            let db = storage.get().await.unwrap();
            db.conn()
                .execute_batch(&format!(
                    "CREATE TEMP TABLE kept AS SELECT repo, proc_key, signature, updated_at \
                     FROM procedure_enrichment;
                     DELETE FROM procedure_enrichment;
                     INSERT INTO procedure_enrichment (repo, proc_key, terms, signature, updated_at) \
                     SELECT repo, proc_key, 'напечатать чек', signature, updated_at FROM kept \
                     ORDER BY proc_key {order};
                     DROP TABLE kept;"
                ))
                .unwrap();
        }
    };
    let keys = |offset: u32, limit: u32| {
        let storage = &storage;
        async move {
            let args = json!({"repo": "default", "query": "чек", "limit": limit, "offset": offset});
            let answer = ask(&SearchTermsTool, storage, args).await;
            let rows = answer["results"].as_array().unwrap();
            rows.iter()
                .map(|r| r["proc_key"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    let mut expected: Vec<String> = modules
        .iter()
        .map(|m| format!("CommonModules/{m}/Ext/Module.bsl::НапечататьЧек"))
        .collect();
    expected.sort();
    for order in ["ASC", "DESC"] {
        renumber(order).await;
        assert_eq!(keys(0, 20).await, expected, "{order}");
        assert_eq!(keys(0, 2).await, expected[..2], "{order}");
        assert_eq!(keys(2, 2).await, expected[2..], "{order}");
    }
}
