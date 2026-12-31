//! Индекс после правки файлов обязан совпадать с построенным с нуля на тех же
//! файлах (#158–#164): сравниваются все таблицы, а не отдельные ответы.

use bsl_extension::{schema::SCHEMA_EXTENSIONS, BslLanguageProcessor};
use code_index_core::extension::LanguageProcessor;
use code_index_core::indexer::Indexer;
use code_index_core::storage::Storage;
use rusqlite::types::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

/// Правка файла: новое содержимое или удаление.
type Edit<'a> = (&'a str, Option<&'a str>);

static CLOCK: AtomicU64 = AtomicU64::new(0);

struct Project {
    dir: TempDir,
    storage: Storage,
}

fn apply(root: &Path, edits: &[Edit]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut changed, mut deleted) = (Vec::new(), Vec::new());
    for (rel, body) in edits {
        let path = root.join(rel);
        match body {
            Some(body) => {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, body).unwrap();
                // Правки идут чаще раза в секунду: без сдвига проход счёл бы файл
                // того же размера неизменным.
                let shift = 2 * CLOCK.fetch_add(1, Ordering::Relaxed);
                let file = std::fs::File::options().write(true).open(&path).unwrap();
                file.set_modified(SystemTime::now() + Duration::from_secs(shift))
                    .unwrap();
                changed.push(path);
            }
            None => {
                std::fs::remove_file(&path).unwrap();
                deleted.push(path);
            }
        }
    }
    (changed, deleted)
}

fn build(root: &Path) -> Storage {
    let mut storage = Storage::open_in_memory().unwrap();
    storage.apply_schema_extensions(SCHEMA_EXTENSIONS).unwrap();
    Indexer::new(&mut storage)
        .full_reindex(root, false)
        .unwrap();
    BslLanguageProcessor::new()
        .index_extras(root, &mut storage)
        .unwrap();
    storage
}

impl Project {
    fn new(files: &[Edit]) -> Self {
        let dir = TempDir::new().unwrap();
        apply(dir.path(), files);
        let storage = build(dir.path());
        Self { dir, storage }
    }

    /// Внести правки точечно.
    fn update(&mut self, edits: &[Edit]) {
        let root = self.dir.path();
        let (changed, deleted) = apply(root, edits);
        Indexer::new(&mut self.storage)
            .full_reindex(root, false)
            .unwrap();
        BslLanguageProcessor::new()
            .index_extras_for_files(root, &mut self.storage, &changed, &deleted)
            .unwrap();
    }

    /// То же и сравнить с построением с нуля.
    fn edit(&mut self, step: &str, edits: &[Edit]) {
        self.update(edits);
        let (updated, full) = (dump(&self.storage), dump(&build(self.dir.path())));
        let mut report = String::new();
        for (row, count) in &updated {
            if full.get(row) != Some(count) {
                report += &format!("  лишнее: {row}\n");
            }
        }
        for (row, count) in &full {
            if updated.get(row) != Some(count) {
                report += &format!("  нет: {row}\n");
            }
        }
        assert!(report.is_empty(), "{step}:\n{report}");
    }

    fn count(&self, sql: &str) -> i64 {
        self.storage
            .conn()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }
}

/// Все строки всех таблиц, кроме служебных, без номеров и времени записи.
fn dump(storage: &Storage) -> BTreeMap<String, usize> {
    let conn = storage.conn();
    let files: HashMap<i64, String> = conn
        .prepare("SELECT id, path FROM files")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE '%fts%' \
             AND name NOT LIKE 'sqlite_%' AND name NOT IN ('index_state', 'embedding_meta')",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let skip = [
        "id",
        "repo",
        "indexed_at",
        "updated_at",
        "mtime",
        "parent_id",
    ];
    let mut out = BTreeMap::new();
    for table in tables {
        let mut stmt = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let columns: Vec<String> = stmt.column_names().map(str::to_string).collect();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let mut line = table.clone();
            for (i, column) in columns.iter().enumerate() {
                if skip.contains(&column.as_str()) {
                    continue;
                }
                let value: Value = row.get(i).unwrap();
                let value = match value {
                    Value::Integer(id) if column == "file_id" => files[&id].clone(),
                    Value::Blob(blob) => format!("{} байт", blob.len()),
                    other => format!("{other:?}"),
                };
                line += &format!(" | {column}={value}");
            }
            *out.entry(line).or_insert(0) += 1;
        }
    }
    out
}

fn object(kind: &str, name: &str, uuid: &str, props: &str, children: &str) -> String {
    format!(
        "<MetaDataObject xmlns:v8=\"v\" xmlns:cfg=\"c\" xmlns:xr=\"x\"><{kind} uuid=\"{uuid}\">\
         <Properties><Name>{name}</Name>{props}</Properties>\
         <ChildObjects>{children}</ChildObjects></{kind}></MetaDataObject>"
    )
}

fn synonym(text: &str) -> String {
    format!("<Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>{text}</v8:content></v8:item></Synonym>")
}

fn configuration(children: &str) -> String {
    object("Configuration", "Конф", "0", "", children)
}

fn schema(table: &str) -> String {
    format!(
        "<DataCompositionSchema xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\
         <dataSet xsi:type=\"DataSetQuery\"><name>Набор</name>\
         <query>ВЫБРАТЬ Т.Ссылка ИЗ {table} КАК Т</query></dataSet></DataCompositionSchema>"
    )
}

const LISTED: &str = "<Catalog>Товары</Catalog><Document>Заказ</Document>\
    <CommonModule>Общий</CommonModule><CommonModule>Вызывающий</CommonModule>\
    <EventSubscription>Подписка</EventSubscription><DefinedType>Владелец</DefinedType>\
    <ExchangePlan>Обмен</ExchangePlan><Report>Отчет</Report>\
    <CommonTemplate>Общая</CommonTemplate><Subsystem>Склад</Subsystem>";
const CATALOG: &str = "Catalogs/Товары.xml";
const CATALOG_MODULE: &str = "Catalogs/Товары/Ext/ObjectModule.bsl";
const FORM: &str = "Catalogs/Товары/Forms/Форма.xml";
const FORM_MODULE: &str = "Catalogs/Товары/Forms/Форма/Ext/Form/Module.bsl";
const SHARED: &str = "CommonModules/Общий/Ext/Module.bsl";
const PLAN: &str = "ExchangePlans/Обмен.xml";
const REPORT: &str = "Reports/Отчет.xml";
const NESTED: &str = "Subsystems/Склад/Subsystems/Виды.xml";
const DEFINED: &str = "DefinedTypes/Владелец.xml";
const SHARED_BODY: &str = "Процедура Прочая() Экспорт\nКонецПроцедуры\n";
const FORM_BODY: &str = "&НаСервере\nПроцедура ПриОткрытии()\n\
    \tОб = РеквизитФормыВЗначение(\"Объект\");\n\tОб.Заполнить();\nКонецПроцедуры\n";

fn catalog(uuid: &str, label: &str) -> String {
    object(
        "Catalog",
        "Товары",
        uuid,
        &synonym(label),
        "<Form>Форма</Form>",
    )
}

fn defined_type() -> String {
    let ty = "<Type><v8:Type>cfg:CatalogRef.Товары</v8:Type></Type>";
    object("DefinedType", "Владелец", "9", ty, "")
}

fn template(kind: &str, name: &str) -> String {
    let ty = "<TemplateType>DataCompositionSchema</TemplateType>";
    object(kind, name, "t", ty, "")
}

fn project() -> Project {
    let conf = configuration(LISTED);
    let cat = catalog("1", "Номенклатура");
    let form = object("Form", "Форма", "2", "<FormType>Managed</FormType>", "");
    let order = object(
        "Document",
        "Заказ",
        "3",
        "",
        "<Attribute uuid=\"4\"><Properties><Name>Товар</Name>\
         <Type><v8:Type>cfg:CatalogRef.Товары</v8:Type></Type></Properties></Attribute>",
    );
    let sub = object(
        "EventSubscription",
        "Подписка",
        "5",
        "<Source><v8:Type>cfg:CatalogObject.Товары</v8:Type></Source>\
         <Event>OnWrite</Event><Handler>CommonModule.Общий.ПриЗаписи</Handler>",
        "",
    );
    let schema = schema("Справочник.Товары");
    Project::new(&[
        ("Configuration.xml", Some(&conf)),
        (CATALOG, Some(&cat)),
        (CATALOG_MODULE, Some("Процедура Заполнить() Экспорт\nКонецПроцедуры\n")),
        (FORM, Some(&form)),
        (
            "Catalogs/Товары/Forms/Форма/Ext/Form.xml",
            Some("<Form><Events><Event name=\"OnOpen\">ПриОткрытии</Event></Events></Form>"),
        ),
        (FORM_MODULE, Some(FORM_BODY)),
        ("Documents/Заказ.xml", Some(&order)),
        ("CommonModules/Общий.xml", Some(&object("CommonModule", "Общий", "6", "", ""))),
        (SHARED, Some(SHARED_BODY)),
        ("CommonModules/Вызывающий.xml", Some(&object("CommonModule", "Вызывающий", "7", "", ""))),
        (
            "CommonModules/Вызывающий/Ext/Module.bsl",
            Some("Процедура Начать() Экспорт\n\tОбщий.НОВАЯ();\n\tГолая();\nКонецПроцедуры\n"),
        ),
        ("EventSubscriptions/Подписка.xml", Some(&sub)),
        (DEFINED, Some(&defined_type())),
        (PLAN, Some(&object("ExchangePlan", "Обмен", "10", "", ""))),
        (
            "ExchangePlans/Обмен/Ext/Content.xml",
            Some("<ExchangePlanContent><Item><Metadata>Catalog.Товары</Metadata></Item></ExchangePlanContent>"),
        ),
        (REPORT, Some(&object("Report", "Отчет", "11", "", "<Template>Схема</Template>"))),
        ("Reports/Отчет/Templates/Схема.xml", Some(&template("Template", "Схема"))),
        ("Reports/Отчет/Templates/Схема/Ext/Template.xml", Some(&schema)),
        ("CommonTemplates/Общая.xml", Some(&template("CommonTemplate", "Общая"))),
        ("CommonTemplates/Общая/Ext/Template.xml", Some(&schema)),
        ("Subsystems/Склад.xml", Some(&object("Subsystem", "Склад", "12", "", "<Subsystem>Виды</Subsystem>"))),
        (NESTED, Some(&object("Subsystem", "Виды", "13", "", ""))),
    ])
}

/// Модуль подменили двоичным образом, а потом вернули текст.
#[test]
fn module_turned_binary_and_back() {
    let mut p = project();
    let functions = "SELECT COUNT(*) FROM functions WHERE name = 'Прочая'";
    assert_eq!(p.count(functions), 1);
    p.edit("модуль стал двоичным", &[(SHARED, Some("\0\u{1}\u{2}"))]);
    assert_eq!(p.count(functions), 0);
    p.edit("текст вернулся", &[(SHARED, Some(SHARED_BODY))]);
    assert_eq!(p.count(functions), 1);
}

/// #158: описание удалили и вернули — формы, модули, макеты и ссылки на месте.
#[test]
fn object_descriptor_removed_and_returned() {
    let mut p = project();
    let read = |rel: &str| std::fs::read_to_string(p.dir.path().join(rel)).unwrap();
    let files = [CATALOG, PLAN, REPORT];
    let bodies = files.map(read);
    p.edit("описания удалены", &files.map(|f| (f, None)));
    let back: Vec<Edit> = files
        .iter()
        .zip(&bodies)
        .map(|(f, b)| (*f, Some(b.as_str())))
        .collect();
    p.edit("описания возвращены", &back);
    for kind in ["exchange_plan_content", "dcs_query"] {
        let sql = format!("SELECT COUNT(*) FROM data_links WHERE link_kind = '{kind}'");
        assert!(p.count(&sql) > 0, "{kind}");
    }
}

/// Проект EDT с подпиской; `src` — папка проекта с косой чертой на конце или пусто.
fn edt_project(src: &str) -> Vec<(String, String)> {
    let mdo = |kind: &str, name: &str, body: &str| {
        format!(
            "<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{name}\">\
             <name>{name}</name>{body}</mdclass:{kind}>"
        )
    };
    let subscription = "<source><types>CatalogObject.Товары</types></source><event>OnWrite</event>\
         <handler>CommonModule.Склад.ПриЗаписи</handler>";
    [
        (
            "Configuration/Configuration.mdo",
            mdo("Configuration", "Конф", ""),
        ),
        ("Catalogs/Товары/Товары.mdo", mdo("Catalog", "Товары", "")),
        (
            "CommonModules/Склад/Склад.mdo",
            mdo("CommonModule", "Склад", ""),
        ),
        (
            "CommonModules/Склад/Module.bsl",
            "Процедура ПриЗаписи(Источник, Отказ) Экспорт\nКонецПроцедуры\n".to_string(),
        ),
        (
            "EventSubscriptions/Запись/Запись.mdo",
            mdo("EventSubscription", "Запись", subscription),
        ),
    ]
    .map(|(path, body)| (format!("{src}{path}"), body))
    .into()
}

fn as_edits(files: &[(String, String)]) -> Vec<Edit<'_>> {
    files
        .iter()
        .map(|(path, body)| (path.as_str(), Some(body.as_str())))
        .collect()
}

/// Описание проекта EDT исчезло и вернулось: данные собираются по новому набору
/// проектов, а не только по файлам пачки. Проект лежит в папке или в самом корне.
#[test]
fn edt_project_descriptor_removed_and_returned() {
    for src in ["src/", ""] {
        let files = edt_project(src);
        let edits = as_edits(&files);
        let mut p = Project::new(&edits);
        p.edit("описания нет", &[(edits[0].0, None)]);
        p.edit("описание возвращено", &edits[..1]);
        assert_eq!(p.count("SELECT COUNT(*) FROM event_subscriptions"), 1);
    }
}

/// Описание проекта EDT записано позже остальных файлов.
#[test]
fn edt_project_descriptor_written_after_other_files() {
    let files = edt_project("src/");
    let edits = as_edits(&files);
    let mut p = Project::new(&edits[1..]);
    p.edit("описание появилось", &edits[..1]);
    assert_eq!(p.count("SELECT COUNT(*) FROM event_subscriptions"), 1);
}

/// Описание убрано у проекта расширения: его объектов в ответах не остаётся.
#[test]
fn edt_extension_descriptor_removed() {
    const MARKER: &str = "extensions/Доработка/src/Configuration/Configuration.mdo";
    let mut files = edt_project("src/");
    files.extend(
        [
            ("Configuration", "Доработка", MARKER),
            (
                "Catalog",
                "Цены",
                "extensions/Доработка/src/Catalogs/Цены/Цены.mdo",
            ),
        ]
        .map(|(kind, name, path)| {
            let body = format!(
                "<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{name}\">\
                 <name>{name}</name></mdclass:{kind}>"
            );
            (path.to_string(), body)
        }),
    );
    let mut p = Project::new(&as_edits(&files));
    let prices = "SELECT COUNT(*) FROM metadata_objects WHERE full_name = 'Catalog.Цены'";
    assert_eq!(p.count(prices), 1);
    p.edit("описание расширения удалено", &[(MARKER, None)]);
    assert_eq!(p.count(prices), 0);
}

/// #158: объект убран из состава вместе со всеми файлами — не остаётся ничего.
#[test]
fn object_removed_with_its_files() {
    let mut p = project();
    let listed = LISTED
        .replace("<Report>Отчет</Report>", "")
        .replace("<ExchangePlan>Обмен</ExchangePlan>", "");
    p.edit(
        "объекты удалены",
        &[
            ("Configuration.xml", Some(&configuration(&listed))),
            (REPORT, None),
            ("Reports/Отчет/Templates/Схема.xml", None),
            ("Reports/Отчет/Templates/Схема/Ext/Template.xml", None),
            (PLAN, None),
            ("ExchangePlans/Обмен/Ext/Content.xml", None),
        ],
    );
    assert_eq!(
        p.count("SELECT COUNT(*) FROM data_links WHERE from_object IN ('Report.Отчет', 'ExchangePlan.Обмен')"),
        0
    );
}

/// Внешние обработки и отчёты в двух раскладках (#202): объект, ссылки, макеты,
/// формы и модули записаны под своими именами, не смешиваются с одноимённым
/// объектом конфигурации, а точечное обновление совпадает с полным проходом.
#[test]
fn external_reports_and_processors() {
    let descriptor = |kind: &str, name: &str, reference: &str, children: &str| {
        format!(
            "<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\" \
             xmlns:cfg=\"http://v8.1c.ru/8.1/data/enterprise/current-config\" \
             xmlns:v8=\"http://v8.1c.ru/8.1/data/core\"><{kind} uuid=\"id-{name}\"><Properties>\
             <Name>{name}</Name></Properties><ChildObjects><Attribute uuid=\"a\"><Properties>\
             <Name>Грядка</Name><Type><v8:Type>cfg:CatalogRef.{reference}</v8:Type></Type>\
             </Properties></Attribute>{children}</ChildObjects></{kind}></MetaDataObject>"
        )
    };
    let template = "<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\"><Template uuid=\"t\">\
         <Properties><Name>Схема</Name><TemplateType>DataCompositionSchema</TemplateType>\
         </Properties></Template></MetaDataObject>";
    let form = "<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\"><Form uuid=\"f\">\
         <Properties><Name>Форма</Name></Properties></Form></MetaDataObject>";
    let form_xml = |event: &str| {
        format!(
            "<Form xmlns=\"http://v8.1c.ru/8.3/xcf/logform\"><Events>\
             <Event name=\"{event}\">Открыть</Event></Events></Form>"
        )
    };
    let module = "Процедура Открыть(Отказ)\nКонецПроцедуры\n";
    let empty =
        "<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\"><Configuration uuid=\"c\">\
         <Properties><Name>Чистка</Name></Properties></Configuration></MetaDataObject>";
    let config = "<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\"><Configuration uuid=\"b\">\
         <Properties><Name>Конф</Name></Properties><ChildObjects><DataProcessor>Чистка</DataProcessor>\
         <CommonModule>Общий</CommonModule></ChildObjects></Configuration></MetaDataObject>";
    let common = "<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\"><CommonModule uuid=\"m\">\
         <Properties><Name>Общий</Name><Server>true</Server></Properties></CommonModule></MetaDataObject>";
    const REPORT: &str = "external/Влажность.xml";
    const REPORT_MODULE: &str = "external/Влажность/Ext/ObjectModule.bsl";
    const REPORT_FORM: &str = "external/Влажность/Forms/Форма/Ext/Form.xml";
    const REPORT_FORM_MODULE: &str = "external/Влажность/Forms/Форма/Ext/Form/Module.bsl";
    const REPORT_SCHEMA: &str = "external/Влажность/Templates/Схема/Ext/Template.xml";
    const UNPACKED: &str = "epf/Чистка базы/DataProcessors/Чистка/Чистка.xml";
    const UNPACKED_FORM: &str = "epf/Чистка базы/DataProcessors/Чистка/Forms/Форма/Ext/Form.xml";
    let report = descriptor(
        "ExternalReport",
        "Влажность",
        "Грядки",
        "<Template>Схема</Template>",
    );
    let unpacked = descriptor("DataProcessor", "Чистка", "Склады", "<Form>Форма</Form>");
    let mut p = Project::new(&[
        ("base/Configuration.xml", Some(config)),
        (
            "base/DataProcessors/Чистка.xml",
            Some(&descriptor("DataProcessor", "Чистка", "Цены", "")),
        ),
        ("base/CommonModules/Общий.xml", Some(common)),
        (
            "base/CommonModules/Общий/Ext/Module.bsl",
            Some("Процедура Записать() Экспорт\nКонецПроцедуры\n"),
        ),
        (REPORT, Some(&report)),
        (
            REPORT_MODULE,
            Some("Процедура Считать() Экспорт\n\tОбщий.Записать();\nКонецПроцедуры\n"),
        ),
        ("external/Влажность/Templates/Схема.xml", Some(template)),
        (REPORT_SCHEMA, Some(&schema("Справочник.Грядки"))),
        ("external/Влажность/Forms/Форма.xml", Some(form)),
        (REPORT_FORM, Some(&form_xml("OnOpen"))),
        (REPORT_FORM_MODULE, Some(module)),
        ("epf/Чистка базы/Configuration.xml", Some(empty)),
        ("epf/Чистка базы/ExternalDataProcessor.json", Some("{}")),
        (
            "epf/Чистка базы/ExternalDataProcessor.obj.bsl",
            Some(module),
        ),
        (UNPACKED, Some(&unpacked)),
        (UNPACKED_FORM, Some(&form_xml("OnOpen"))),
    ]);
    let object =
        |name: &str| format!("SELECT COUNT(*) FROM metadata_objects WHERE full_name = '{name}'");
    let links = |from: &str, kind: &str| {
        format!(
            "SELECT COUNT(*) FROM data_links WHERE from_object = '{from}' AND link_kind = '{kind}'"
        )
    };
    for name in [
        "ExternalReport.Влажность",
        "ExternalReport.Влажность.Template.Схема",
        "ExternalDataProcessor.Чистка",
        "DataProcessor.Чистка",
    ] {
        assert_eq!(p.count(&object(name)), 1, "{name}");
    }
    assert_eq!(p.count(&links("ExternalReport.Влажность", "attr")), 1);
    assert_eq!(p.count(&links("ExternalReport.Влажность", "dcs_query")), 1);
    assert_eq!(p.count(&links("DataProcessor.Чистка", "attr")), 1);
    assert_eq!(
        p.count("SELECT COUNT(*) FROM metadata_modules WHERE full_name LIKE 'External%'"),
        3
    );
    assert_eq!(
        p.count("SELECT COUNT(*) FROM metadata_forms WHERE owner_full_name LIKE 'External%'"),
        2
    );
    p.edit(
        "состав основы",
        &[(
            "base/Configuration.xml",
            Some(&config.replace("<DataProcessor>Чистка</DataProcessor>", "")),
        )],
    );
    assert_eq!(p.count(&object("ExternalReport.Влажность")), 1);
    assert_eq!(p.count(&object("ExternalDataProcessor.Чистка")), 1);
    p.edit(
        "состав возвращён",
        &[("base/Configuration.xml", Some(config))],
    );
    // Под именем папки или одноимённого объекта конфигурации этих форм быть не должно.
    let forms = "SELECT COUNT(*) FROM metadata_forms";
    assert_eq!(p.count(forms), 2);

    p.edit(
        "описание отчёта",
        &[(
            REPORT,
            Some(&descriptor("ExternalReport", "Влажность", "Теплицы", "")),
        )],
    );
    p.edit(
        "схема отчёта",
        &[(REPORT_SCHEMA, Some(&schema("Документ.Полив")))],
    );
    p.edit(
        "форма отчёта",
        &[(REPORT_FORM, Some(&form_xml("OnCreateAtServer")))],
    );
    p.edit(
        "процедура формы переименована",
        &[(
            REPORT_FORM_MODULE,
            Some("Процедура Закрыть()\nКонецПроцедуры\n"),
        )],
    );
    p.edit("модуль отчёта удалён", &[(REPORT_MODULE, None)]);
    p.edit(
        "форма обработки",
        &[(UNPACKED_FORM, Some(&form_xml("OnClose")))],
    );
    p.edit(
        "код обработки",
        &[(
            "epf/Чистка базы/ExternalDataProcessor.obj.bsl",
            Some("// пусто\n"),
        )],
    );
    // Второй объект с тем же именем: оба получают в имя папку.
    p.edit(
        "повтор имени",
        &[
            ("epf/Чистка 2/Configuration.xml", Some(empty)),
            ("epf/Чистка 2/ExternalDataProcessor.json", Some("{}")),
            (
                "epf/Чистка 2/DataProcessors/Чистка/Чистка.xml",
                Some(&unpacked),
            ),
        ],
    );
    assert_eq!(
        p.count(&object("ExternalDataProcessor.Чистка (epf/Чистка 2)")),
        1
    );
    // Правка одной обработки не трогает другие, а её тёзка сохраняет папку в имени.
    p.edit(
        "форма у обработки с тёзкой",
        &[(UNPACKED_FORM, Some(&form_xml("OnOpen")))],
    );
    let renamed = descriptor("DataProcessor", "Уборка", "Склады", "");
    p.edit(
        "тёзка переименован",
        &[(
            "epf/Чистка 2/DataProcessors/Чистка/Чистка.xml",
            Some(&renamed),
        )],
    );
    assert_eq!(p.count(&object("ExternalDataProcessor.Чистка")), 1);
    assert_eq!(p.count(&object("ExternalDataProcessor.Уборка")), 1);
    p.edit(
        "тёзка вернулся",
        &[(
            "epf/Чистка 2/DataProcessors/Чистка/Чистка.xml",
            Some(&unpacked),
        )],
    );
    p.edit(
        "повтор убран",
        &[
            ("epf/Чистка 2/Configuration.xml", None),
            ("epf/Чистка 2/ExternalDataProcessor.json", None),
            ("epf/Чистка 2/DataProcessors/Чистка/Чистка.xml", None),
        ],
    );
    assert_eq!(p.count(&object("ExternalDataProcessor.Чистка")), 1);
    // Без признака папка — обычная область, и её форма принадлежит `DataProcessors.Чистка`.
    const MARKER: &str = "epf/Чистка базы/ExternalDataProcessor.json";
    let own_form =
        "SELECT COUNT(*) FROM metadata_forms WHERE owner_full_name = 'DataProcessors.Чистка'";
    p.edit("признак обработки удалён", &[(MARKER, None)]);
    assert_eq!(p.count(own_form), 1);
    p.edit("признак обработки вернулся", &[(MARKER, Some("{}"))]);
    assert_eq!(p.count(own_form), 0);

    // Форма и её модуль остались на диске, но описания у них больше нет.
    p.edit("описание отчёта удалено", &[(REPORT, None)]);
    assert_eq!(p.count(&object("ExternalReport.Влажность")), 0);
    assert_eq!(p.count(forms), 1);
    p.edit("описание отчёта вернулось", &[(REPORT, Some(&report))]);
    assert_eq!(p.count(forms), 2);
}

/// Объект есть и в основе, и в проекте расширения EDT: правка описания в основе не
/// стирает связи реквизитов расширения, а удаление оставляет объект расширения.
#[test]
fn edt_object_of_two_projects() {
    const CATALOG: &str = "src/Catalogs/Товары/Товары.mdo";
    let mdo = |kind: &str, name: &str, body: &str| {
        format!(
            "<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{name}\">\
             <name>{name}</name>{body}</mdclass:{kind}>"
        )
    };
    let conf = mdo("Configuration", "Конф", "");
    let catalog = |label: &str, attribute: &str| {
        let body = format!(
            "<synonym><key>ru</key><value>{label}</value></synonym>\
             <attributes uuid=\"{attribute}\"><name>{attribute}</name>\
             <type><types>CatalogRef.{attribute}</types></type></attributes>"
        );
        mdo("Catalog", "Товары", &body)
    };
    let mut p = Project::new(&[
        ("src/Configuration/Configuration.mdo", Some(&conf)),
        (CATALOG, Some(&catalog("Товары", "Склад"))),
        (
            "extensions/Доработка/src/Configuration/Configuration.mdo",
            Some(&mdo("Configuration", "Доработка", "")),
        ),
        (
            "extensions/Доработка/src/Catalogs/Товары/Товары.mdo",
            Some(&catalog("Заимствованный", "Расш_Цена")),
        ),
    ]);
    let links = "SELECT COUNT(*) FROM data_links WHERE from_object = 'Catalog.Товары'";
    p.edit(
        "правка в основе",
        &[(CATALOG, Some(&catalog("Запчасти", "Поставщик")))],
    );
    assert_eq!(p.count(links), 2);
    p.edit("удаление в основе", &[(CATALOG, None)]);
    assert_eq!(p.count(links), 1);

    // Макет есть в обоих проектах: файл в основе изменён, затем удалён.
    const SCHEMA: &str = "Reports/Продажи/Templates/Схема/Template.dcs";
    let (base, extension) = (
        format!("src/{SCHEMA}"),
        format!("extensions/Доработка/src/{SCHEMA}"),
    );
    let report = mdo(
        "Report",
        "Продажи",
        "<templates uuid=\"t\"><name>Схема</name>\
         <templateType>DataCompositionSchema</templateType></templates>",
    );
    p.edit(
        "отчёт в двух проектах",
        &[
            ("src/Reports/Продажи/Продажи.mdo", Some(&report)),
            (
                "extensions/Доработка/src/Reports/Продажи/Продажи.mdo",
                Some(&report),
            ),
            (&base, Some(&schema("Справочник.Товары"))),
            (&extension, Some(&schema("Документ.Заказ"))),
        ],
    );
    p.edit(
        "схема в основе изменена",
        &[(&base, Some(&schema("Справочник.Склады")))],
    );
    // Описание в основе макет больше не называет: паспорт и схема взяты из расширения,
    // и удаление файла в основе не должно их снять.
    p.edit(
        "макет убран из описания в основе",
        &[(
            "src/Reports/Продажи/Продажи.mdo",
            Some(&mdo("Report", "Продажи", "")),
        )],
    );
    p.edit("схема в основе удалена", &[(&base, None)]);
}

/// Права, общий макет, подписка и модуль объекта из двух проектов EDT: правка и
/// удаление в основе обновляют их точечно и так же, как полный проход (#201).
#[test]
fn edt_rights_templates_and_subscriptions_of_two_projects() {
    const EXT: &str = "extensions/Доработка/src";
    let mdo = |kind: &str, name: &str, body: &str| {
        format!(
            "<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{name}\">\
             <name>{name}</name>{body}</mdclass:{kind}>"
        )
    };
    let rights = |object: &str| {
        format!(
            "<Rights xmlns=\"http://v8.1c.ru/8.2/roles\"><object><name>Catalog.{object}</name>\
             <right><name>Read</name><value>true</value></right></object></Rights>"
        )
    };
    let subscription = |source: &str, event: &str| {
        let body = format!(
            "<source><types>DocumentObject.{source}</types></source><event>{event}</event>\
             <handler>CommonModule.Общий.Обработать</handler>"
        );
        mdo("EventSubscription", "Подписка", &body)
    };
    let catalog = |label: &str| {
        let body = format!("<synonym><key>ru</key><value>{label}</value></synonym>");
        mdo("Catalog", "Товары", &body)
    };
    let common = mdo("CommonTemplate", "Общая", "");
    let ext = |path: &str| format!("{EXT}/{path}");
    const ROLE: &str = "Roles/Кладовщик/Rights.rights";
    const TEMPLATE: &str = "CommonTemplates/Общая/Template.dcs";
    const SUBSCRIPTION: &str = "EventSubscriptions/Подписка/Подписка.mdo";
    const CATALOG_MDO: &str = "Catalogs/Товары/Товары.mdo";
    let base = |path: &str| format!("src/{path}");
    let mut p = Project::new(&[
        (
            "src/Configuration/Configuration.mdo",
            Some(&mdo("Configuration", "Конф", "")),
        ),
        (
            &ext("Configuration/Configuration.mdo"),
            Some(&mdo("Configuration", "Доработка", "")),
        ),
        (&base(ROLE), Some(&rights("Товары"))),
        (&ext(ROLE), Some(&rights("Склады"))),
        (&base("CommonTemplates/Общая/Общая.mdo"), Some(&common)),
        (&ext("CommonTemplates/Общая/Общая.mdo"), Some(&common)),
        (&base(TEMPLATE), Some(&schema("Справочник.Товары"))),
        (&ext(TEMPLATE), Some(&schema("Документ.Заказ"))),
        (
            &base(SUBSCRIPTION),
            Some(&subscription("Заказ", "BeforeWrite")),
        ),
        (
            &ext(SUBSCRIPTION),
            Some(&subscription("Возврат", "OnWrite")),
        ),
        (&base(CATALOG_MDO), Some(&catalog("Товары"))),
        (&ext(CATALOG_MDO), Some(&catalog("Заимствованный"))),
        (
            &ext("Catalogs/Товары/ObjectModule.bsl"),
            Some("Процедура Заполнить() Экспорт\nКонецПроцедуры\n"),
        ),
    ]);
    let rights_count = "SELECT COUNT(*) FROM role_rights WHERE role_name = 'Кладовщик'";
    p.edit("права в основе", &[(&base(ROLE), Some(&rights("Цены")))]);
    assert_eq!(p.count(rights_count), 2);
    p.edit("права в основе удалены", &[(&base(ROLE), None)]);
    assert_eq!(p.count(rights_count), 1);
    p.edit(
        "общий макет в основе",
        &[(&base(TEMPLATE), Some(&schema("Справочник.Склады")))],
    );
    p.edit("общий макет в основе удалён", &[(&base(TEMPLATE), None)]);
    p.edit(
        "подписка в основе",
        &[(&base(SUBSCRIPTION), Some(&subscription("Заказ", "OnCopy")))],
    );
    p.edit("подписка в основе удалена", &[(&base(SUBSCRIPTION), None)]);
    assert_eq!(p.count("SELECT COUNT(*) FROM event_subscriptions"), 1);
    // Слова процедур модуля расширения зависят от синонима объекта.
    p.edit(
        "синоним в основе",
        &[(&base(CATALOG_MDO), Some(&catalog("Запчасти")))],
    );
    p.edit("справочник в основе удалён", &[(&base(CATALOG_MDO), None)]);
}

/// #161: повреждённый определяемый тип не убирает подписки.
#[test]
fn broken_defined_type_keeps_subscriptions() {
    let mut p = project();
    let whole = defined_type();
    let half = &whole[..whole.len() / 2];
    let half = &half[..half.rfind('<').unwrap() + 1];
    p.edit("тип повреждён", &[(DEFINED, Some(half))]);
    assert_eq!(p.count("SELECT COUNT(*) FROM event_subscriptions"), 1);
    p.edit("тип исправлен", &[(DEFINED, Some(&whole))]);
}

/// Форма зовёт метод общего модуля, а в модуле её объекта есть экспортный метод с тем же
/// именем: вызов не уходит в модуль объекта, даже если у общего модуля экспорта нет.
#[test]
fn form_call_of_common_module_without_exports() {
    let conf = configuration("<CommonModule>Цены</CommonModule><Catalog>Товары</Catalog>");
    let export = "Процедура Прочая() Экспорт\nКонецПроцедуры\n";
    let private = "Процедура Прочая()\nКонецПроцедуры\n";
    // Во втором случае слово `CommonModules` есть и в имени папки выгрузки.
    for root in ["", "SharedCommonModules/"] {
        let at = |path: &str| format!("{root}{path}");
        let common = at("CommonModules/Цены/Ext/Module.bsl");
        let mut p = Project::new(&[
            (&at("Configuration.xml"), Some(&conf)),
            (&at(CATALOG), Some(&catalog("1", "Номенклатура"))),
            (
                &at("CommonModules/Цены.xml"),
                Some(&object("CommonModule", "Цены", "2", "", "")),
            ),
            (&common, Some(private)),
            (
                &at(CATALOG_MODULE),
                Some("Процедура Заполнить() Экспорт\nКонецПроцедуры\n"),
            ),
            (
                &at(FORM_MODULE),
                Some("Процедура Начать()\n\tЦены.Заполнить();\nКонецПроцедуры\n"),
            ),
        ]);
        let resolved = "SELECT COUNT(callee_proc_key) FROM proc_call_graph \
             WHERE callee_proc_name = 'Цены.Заполнить'";
        assert_eq!(p.count(resolved), 0, "{root}");
        p.edit("экспорт появился", &[(&common, Some(export))]);
        p.edit("экспорта не осталось", &[(&common, Some(private))]);
        assert_eq!(p.count(resolved), 0, "{root}");
        p.edit("общего модуля нет", &[(&common, None)]);
        assert_eq!(p.count(resolved), 1, "{root}");
    }
}

/// #163: вызовы, подписки и обработчики следуют за правкой чужого модуля.
#[test]
fn call_graph_follows_other_modules() {
    let mut p = project();
    let export = |name: &str| format!("{SHARED_BODY}Процедура {name}() Экспорт\nКонецПроцедуры\n");
    p.edit("другой регистр", &[(SHARED, Some(&export("Новая")))]);
    p.edit("голое имя", &[(SHARED, Some(&export("Голая")))]);
    p.edit(
        "обработчик подписки",
        &[(SHARED, Some(&export("ПриЗаписи")))],
    );
    p.edit("методов нет", &[(SHARED, Some(SHARED_BODY))]);
    let private = "Процедура Заполнить()\nКонецПроцедуры\n";
    p.edit("вызов из формы", &[(CATALOG_MODULE, Some(private))]);
    let other = "Процедура Другая()\nКонецПроцедуры\n";
    p.edit("обработчика формы нет", &[(FORM_MODULE, Some(other))]);
    p.edit("обработчик формы есть", &[(FORM_MODULE, Some(FORM_BODY))]);
}

/// Модуль появился на диске, когда ядро уже закончило проход, а надстройка ещё строится:
/// перечень модулей его видит, граф — нет. Следующая пачка обязана вернуть вызов его
/// несуществующего метода, отброшенный вместе с вызовами неизвестных имён.
#[test]
fn module_appeared_during_full_build() {
    let conf = configuration("<CommonModule>Общий</CommonModule><CommonModule>Цены</CommonModule>");
    let mut p = Project::new(&[
        ("Configuration.xml", Some(&conf)),
        (
            "CommonModules/Общий.xml",
            Some(&object("CommonModule", "Общий", "1", "", "")),
        ),
        (
            "CommonModules/Цены.xml",
            Some(&object("CommonModule", "Цены", "2", "", "")),
        ),
        (
            "CommonModules/Цены/Ext/Module.bsl",
            Some("Процедура Начать()\n\tОбщий.НетТакого();\nКонецПроцедуры\n"),
        ),
    ]);
    let kept = "SELECT COUNT(*) FROM proc_call_graph WHERE callee_proc_name = 'Общий.НетТакого'";
    assert_eq!(p.count(kept), 0);
    apply(p.dir.path(), &[(SHARED, Some(SHARED_BODY))]);
    BslLanguageProcessor::new()
        .index_extras(p.dir.path(), &mut p.storage)
        .unwrap();
    p.edit("событие о модуле", &[(SHARED, Some(SHARED_BODY))]);
    assert_eq!(p.count(kept), 1);
}

/// `_` в имени — не подстановочный знак: удаление `Склад_А` не трогает модуль формы
/// объекта `Склад1А`.
#[test]
fn removed_object_keeps_modules_of_similar_name() {
    const MODULE: &str = "Catalogs/Склад1А/Forms/Форма/Ext/Form/Module.bsl";
    let conf = "Configuration.xml";
    let info = "ConfigDumpInfo.xml";
    let both = "<Catalog>Склад_А</Catalog><Catalog>Склад1А</Catalog>";
    let mut p = Project::new(&[
        (conf, Some(&configuration(both))),
        (
            info,
            Some(&dump_info(&["Catalog.Склад_А", "Catalog.Склад1А"], "a1")),
        ),
        (
            "Catalogs/Склад_А.xml",
            Some(&object("Catalog", "Склад_А", "1", "", "")),
        ),
        (
            "Catalogs/Склад1А.xml",
            Some(&object("Catalog", "Склад1А", "2", "", "<Form>Форма</Form>")),
        ),
        (
            "Catalogs/Склад1А/Forms/Форма.xml",
            Some(&object(
                "Form",
                "Форма",
                "3",
                "<FormType>Managed</FormType>",
                "",
            )),
        ),
        (MODULE, Some(FORM_BODY)),
    ]);
    p.edit(
        "сосед удалён",
        &[
            ("Catalogs/Склад_А.xml", None),
            (conf, Some(&configuration("<Catalog>Склад1А</Catalog>"))),
            (info, Some(&dump_info(&["Catalog.Склад1А"], "a1"))),
        ],
    );
    let kept = format!("SELECT count(*) FROM metadata_modules WHERE code_path = '{MODULE}'");
    assert_eq!(p.count(&kept), 1);
}

/// Событие об удалении модуля потерялось: сверка с описью снимает его строку, хотя
/// описание объекта осталось.
#[test]
fn dump_info_edit_drops_missing_module() {
    let info = "ConfigDumpInfo.xml";
    let mut p = Project::new(&[
        (
            "Configuration.xml",
            Some(&configuration("<Catalog>Товары</Catalog>")),
        ),
        (info, Some(&dump_info(&["Catalog.Товары"], "a1"))),
        (CATALOG, Some(&catalog("1", "Номенклатура"))),
        (
            CATALOG_MODULE,
            Some("Процедура Заполнить() Экспорт\nКонецПроцедуры\n"),
        ),
    ]);
    let rows = "SELECT count(*) FROM metadata_modules";
    assert_eq!(p.count(rows), 1);
    std::fs::remove_file(p.dir.path().join(CATALOG_MODULE)).unwrap();
    // Слова процедур ведёт событие модуля, поэтому весь индекс здесь не сравнивается.
    p.update(&[(info, Some(&dump_info(&[], "a1")))]);
    assert_eq!(p.count(rows), 0);
}

/// Описание копии в расширении удалено вместе со строкой описи: её модуль уходит из
/// перечня, и вызовы из него пересчитываются, хотя сам модуль не менялся.
#[test]
fn dump_info_edit_recomputes_calls_of_object_modules() {
    let conf = configuration("<Catalog>Товары</Catalog>");
    let info = "extensions/Доработка/ConfigDumpInfo.xml";
    let copy = "extensions/Доработка/Catalogs/Товары.xml";
    let mut p = Project::new(&[
        ("base/Configuration.xml", Some(&conf)),
        ("base/Catalogs/Товары.xml", Some(&object("Catalog", "Товары", "1", "", ""))),
        (
            "base/Catalogs/Товары/Ext/ObjectModule.bsl",
            Some("Процедура Рассчитать()\nКонецПроцедуры\n"),
        ),
        ("extensions/Доработка/Configuration.xml", Some(&conf)),
        (copy, Some(&object("Catalog", "Товары", "2", "", ""))),
        (
            "extensions/Доработка/Catalogs/Товары/Ext/ObjectModule.bsl",
            Some("&Вместо(\"Рассчитать\")\nПроцедура Расш_Рассчитать()\n\tПродолжитьВызов();\nКонецПроцедуры\n"),
        ),
        (info, Some(&dump_info(&["Catalog.Товары"], "a1"))),
    ]);
    let resolved = "SELECT count(*) FROM proc_call_graph \
         WHERE callee_proc_name = 'ПродолжитьВызов' AND callee_proc_key IS NOT NULL";
    assert_eq!(p.count(resolved), 1);
    p.edit(
        "копии в расширении нет",
        &[(copy, None), (info, Some(&dump_info(&[], "a1")))],
    );
    assert_eq!(p.count(resolved), 0);
}

/// Код на других языках в проекте 1С: его вызовы есть в графе после полного прохода,
/// значит, правка и удаление файла обязаны их обновить.
#[test]
fn code_in_other_languages_updates_the_graph() {
    let mut p = project();
    p.edit(
        "файлы появились",
        &[
            (
                "tools/a.js",
                Some("function h() {}\nfunction old() { h(); }\n"),
            ),
            (
                "tools/b.py",
                Some("def x():\n    y()\n\ndef y():\n    pass\n"),
            ),
        ],
    );
    let edges = "SELECT count(*) FROM proc_call_graph WHERE caller_proc_key LIKE 'tools/%'";
    assert_eq!(p.count(edges), 2);
    p.edit(
        "функция исчезла, вызов переехал",
        &[(
            "tools/a.js",
            Some("function h() {}\nfunction* g() { yield h(); }\nh();\n"),
        )],
    );
    assert_eq!(p.count(edges), 3);
    p.edit("файл удалён", &[("tools/b.py", None)]);
    assert_eq!(p.count(edges), 2);
}

/// #164: вложенная подсистема, общий макет, идентификатор и синоним объекта,
/// описание, сменившее вид файла.
#[test]
fn descriptors_refresh_everything_derived_from_them() {
    let mut p = project();
    p.edit("вложенная подсистема удалена", &[(NESTED, None)]);
    p.edit(
        "запрос общего макета",
        &[(
            "CommonTemplates/Общая/Ext/Template.xml",
            Some(&schema("Документ.Заказ")),
        )],
    );
    p.edit(
        "идентификатор",
        &[(CATALOG, Some(&catalog("99", "Номенклатура")))],
    );
    p.edit("синоним", &[(CATALOG, Some(&catalog("99", "Ассортимент")))]);
    let form = std::fs::read_to_string(p.dir.path().join(FORM)).unwrap();
    let broken = &form[..form.find("<Name>").unwrap()];
    p.edit("описание оборвано", &[(FORM, Some(broken))]);
    p.edit("описание целое", &[(FORM, Some(&form))]);
}

/// Схема общего макета EDT следует и за содержимым (`Template.dcs` лежит прямо в
/// папке макета), и за описанием.
#[test]
fn edt_common_template_schema_follows_content() {
    const CONTENT: &str = "src/CommonTemplates/Общая/Template.dcs";
    const DESCRIPTOR: &str = "src/CommonTemplates/Общая/Общая.mdo";
    let mdo = |kind: &str, name: &str, body: &str| {
        format!(
            "<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{name}\">\
             <name>{name}</name>{body}</mdclass:{kind}>"
        )
    };
    let conf = mdo("Configuration", "Конф", "");
    let descriptor = |label: &str| {
        let body = format!(
            "<synonym><key>ru</key><value>{label}</value></synonym>\
             <templateType>DataCompositionSchema</templateType>"
        );
        mdo("CommonTemplate", "Общая", &body)
    };
    let mut p = Project::new(&[
        ("src/Configuration/Configuration.mdo", Some(&conf)),
        (DESCRIPTOR, Some(&descriptor("Общая"))),
        (CONTENT, Some(&schema("Справочник.Товары"))),
    ]);
    let queries = "SELECT COUNT(*) FROM data_links WHERE link_kind = 'dcs_query'";
    let edited = schema("Документ.Заказ");
    p.edit("содержимое изменено", &[(CONTENT, Some(&edited))]);
    p.edit(
        "описание изменено",
        &[(DESCRIPTOR, Some(&descriptor("Новая")))],
    );
    assert_eq!(p.count(queries), 1);
    p.edit("описание удалено", &[(DESCRIPTOR, None)]);
    p.edit(
        "описание возвращено",
        &[(DESCRIPTOR, Some(&descriptor("Новая")))],
    );
    p.edit("содержимое удалено", &[(CONTENT, None)]);
    p.edit(
        "содержимое повреждено",
        &[(CONTENT, Some(&edited[..edited.len() / 2]))],
    );
    p.edit("содержимое возвращено", &[(CONTENT, Some(&edited))]);
    assert_eq!(p.count(queries), 1);
}

/// Перечень объектов ведёт `Configuration.xml`: правка описания объекта, которого
/// в составе нет, его не заводит; порядок прихода описания и состава не важен.
#[test]
fn configuration_lists_objects() {
    let mut p = project();
    let body = |note: &str| {
        object(
            "Report",
            "Новый",
            "20",
            &format!("<Comment>{note}</Comment>"),
            "",
        )
    };
    let listed = configuration(&format!("{LISTED}<Report>Новый</Report>"));
    let plain = configuration(LISTED);
    let file = "Reports/Новый.xml";
    p.edit("описание без состава", &[(file, Some(&body("1")))]);
    p.edit("правка вне состава", &[(file, Some(&body("2")))]);
    p.edit("добавлен в состав", &[("Configuration.xml", Some(&listed))]);
    p.edit("описание удалено", &[(file, None)]);
    p.edit("описание возвращено", &[(file, Some(&body("3")))]);
    p.edit("убран из состава", &[("Configuration.xml", Some(&plain))]);
}

fn dump_info(objects: &[&str], version: &str) -> String {
    let rows: String = objects
        .iter()
        .map(|name| {
            format!("<Metadata name=\"{name}\" id=\"{name}\" configVersion=\"{version}\"/>")
        })
        .collect();
    format!("<ConfigDumpInfo><ConfigVersions>{rows}</ConfigVersions></ConfigDumpInfo>")
}

/// Обработчик формы EDT записан в модуле дважды: адрес у него прежний, одинаковый
/// после правки и при построении с нуля.
#[test]
fn edt_form_handler_defined_twice() {
    const MODULE: &str = "src/CommonForms/Общая/Module.bsl";
    let mdo = |kind: &str, name: &str| {
        format!(
            "<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{name}\">\
             <name>{name}</name></mdclass:{kind}>"
        )
    };
    let form = "<form:Form xmlns:form=\"http://g5.1c.ru/v8/dt/form\"><handlers>\
                <event>OnOpen</event><name>ПриОткрытии</name></handlers></form:Form>";
    let once = "Процедура ПриОткрытии()\nКонецПроцедуры\n";
    let mut p = Project::new(&[
        (
            "src/Configuration/Configuration.mdo",
            Some(&mdo("Configuration", "Конф")),
        ),
        (
            "src/CommonForms/Общая/Общая.mdo",
            Some(&mdo("CommonForm", "Общая")),
        ),
        ("src/CommonForms/Общая/Form.form", Some(form)),
        (MODULE, Some(once)),
    ]);
    let resolved = "SELECT count(*) FROM proc_call_graph \
         WHERE call_type = 'form_event' AND callee_proc_key IS NOT NULL";
    assert_eq!(p.count(resolved), 1);
    p.edit("второй такой же", &[(MODULE, Some(&once.repeat(2)))]);
    assert_eq!(p.count(resolved), 1);
    p.edit("снова один", &[(MODULE, Some(once))]);
}

/// Имя формы EDT записано на диске в NFD: правка её модуля обновляет те же рёбра.
#[test]
fn edt_form_name_in_nfd() {
    const NAME: &str = "Мои\u{306}";
    let mdo = |kind: &str, name: &str| {
        format!(
            "<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{name}\">\
             <name>{name}</name></mdclass:{kind}>"
        )
    };
    let form = "<form:Form xmlns:form=\"http://g5.1c.ru/v8/dt/form\"><handlers>\
                <event>OnOpen</event><name>ПриОткрытии</name></handlers></form:Form>";
    let dir = format!("src/CommonForms/{NAME}");
    let module = format!("{dir}/Module.bsl");
    let mut p = Project::new(&[
        (
            "src/Configuration/Configuration.mdo",
            Some(&mdo("Configuration", "Конф")),
        ),
        (&format!("{dir}/{NAME}.mdo"), Some(&mdo("CommonForm", NAME))),
        (&format!("{dir}/Form.form"), Some(form)),
        (&module, Some("Процедура Прочая()\nКонецПроцедуры\n")),
    ]);
    let resolved = "SELECT count(*) FROM proc_call_graph \
         WHERE call_type = 'form_event' AND callee_proc_key IS NOT NULL";
    assert_eq!(p.count(resolved), 0);
    p.edit(
        "обработчик появился",
        &[(&module, Some("Процедура ПриОткрытии()\nКонецПроцедуры\n"))],
    );
    assert_eq!(p.count(resolved), 1);
}

/// Папки записаны на диске в NFD, как после macOS, а имена в коде и в запросах в NFC.
#[test]
fn folder_names_in_nfd() {
    const MODULE: &str = "CommonModules/Краи\u{306}/Ext/Module.bsl";
    const MANAGER: &str = "Catalogs/Е\u{308}лка/Ext/ManagerModule.bsl";
    const RIGHTS: &str = "Roles/Бригадныи\u{306}/Ext/Rights.xml";
    const ROLE: &str = "SELECT count(*) FROM role_rights WHERE role_name = 'Бригадный'";
    const FOUND: &str = "SELECT count(*) FROM proc_call_graph WHERE callee_proc_key IS NOT NULL";
    let conf = configuration(
        "<CommonModule>Край</CommonModule><CommonModule>Вызов</CommonModule>\
         <Catalog>Ёлка</Catalog><Role>Бригадный</Role>",
    );
    let rights = |right: &str| {
        format!(
            "<Rights><object><name>Catalog.Ёлка</name><right><name>{right}</name>\
             <value>true</value></right></object></Rights>"
        )
    };
    let body = "Процедура Проверить() Экспорт\nКонецПроцедуры\n";
    let mut p = Project::new(&[
        ("Configuration.xml", Some(&conf)),
        (MODULE, Some(body)),
        (
            MANAGER,
            Some("Процедура Найти() Экспорт\nКонецПроцедуры\n"),
        ),
        (
            "CommonModules/Вызов/Ext/Module.bsl",
            Some("Процедура Т() Экспорт\n\tКрай.Проверить();\n\tСправочники.Ёлка.Найти();\nКонецПроцедуры\n"),
        ),
        (RIGHTS, Some(&rights("Read"))),
    ]);
    assert_eq!((p.count(FOUND), p.count(ROLE)), (2, 1));
    p.edit("права сменились", &[(RIGHTS, Some(&rights("Insert")))]);
    p.edit("модуля нет", &[(MODULE, None)]);
    assert_eq!((p.count(FOUND), p.count(ROLE)), (1, 1));
    p.edit("модуль вернулся", &[(MODULE, Some(body))]);
    assert_eq!(p.count(FOUND), 2);

    let mdo = |kind: &str, name: &str| {
        format!(
            "<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{name}\">\
             <name>{name}</name></mdclass:{kind}>"
        )
    };
    const CATALOG: &str = "src/Catalogs/Е\u{308}лка/Е\u{308}лка.mdo";
    const EDT_RIGHTS: &str = "src/Roles/Бригадныи\u{306}/Rights.rights";
    const OBJECT: &str = "SELECT count(*) FROM metadata_objects WHERE full_name = 'Catalog.Ёлка'";
    let catalog = mdo("Catalog", "Ёлка");
    let mut p = Project::new(&[
        (
            "src/Configuration/Configuration.mdo",
            Some(&mdo("Configuration", "Конф")),
        ),
        (CATALOG, Some(&catalog)),
        (EDT_RIGHTS, Some(&rights("Read"))),
    ]);
    assert_eq!((p.count(OBJECT), p.count(ROLE)), (1, 1));
    p.edit("права сменились", &[(EDT_RIGHTS, Some(&rights("Insert")))]);
    p.edit("описания нет", &[(CATALOG, None)]);
    assert_eq!((p.count(OBJECT), p.count(ROLE)), (0, 1));
    p.edit("описание вернулось", &[(CATALOG, Some(&catalog))]);
    assert_eq!(p.count(OBJECT), 1);
}

/// Опись выгрузки в индекс файлов не входит, поэтому её правку при остановленном
/// демоне находит отдельная проверка, а не проход по файлам.
#[test]
fn dump_info_edits_are_seen() {
    let mut p = project();
    let changed =
        |p: &Project| BslLanguageProcessor::new().changed_side_files(p.dir.path(), &p.storage);
    let file = "ConfigDumpInfo.xml";
    let path = p.dir.path().join(file);
    assert!(changed(&p).is_empty());

    let first = dump_info(&["Catalog.Товары", "Document.Заказ"], "a1");
    apply(p.dir.path(), &[(file, Some(&first))]);
    assert_eq!(changed(&p), std::slice::from_ref(&path));
    p.edit("опись появилась", &[(file, Some(&first))]);
    assert!(changed(&p).is_empty());

    p.edit(
        "версии",
        &[(
            file,
            Some(&dump_info(&["Catalog.Товары", "Document.Заказ"], "b2")),
        )],
    );
    p.edit(
        "объекта нет в описи",
        &[(file, Some(&dump_info(&["Document.Заказ"], "b2")))],
    );
    assert!(changed(&p).is_empty());
    std::fs::remove_file(&path).unwrap();
    assert_eq!(changed(&p), [path]);
}

/// Папка с описаниями EDT, но без `Configuration.mdo` - не проект: правка в ней не заводит
/// строку в перечне модулей и не трогает одноимённые права и макеты проекта.
#[test]
fn edt_module_outside_projects() {
    let mdo = |kind: &str, name: &str, body: &str| {
        format!(
            "<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{name}\">\
             <name>{name}</name>{body}</mdclass:{kind}>"
        )
    };
    let conf = mdo("Configuration", "Конф", "");
    let role = mdo("Role", "Кладовщик", "");
    let report = mdo(
        "Report",
        "Продажи",
        "<templates uuid=\"t\"><name>Схема</name>\
         <templateType>DataCompositionSchema</templateType></templates>",
    );
    let rights = |right: &str| {
        format!(
            "<Rights xmlns=\"http://v8.1c.ru/8.2/roles\"><object><name>Report.Продажи</name>\
             <right><name>{right}</name><value>true</value></right></object></Rights>"
        )
    };
    let (own, other) = (schema("Справочник.Товары"), schema("Документ.Заказ"));
    let mut p = Project::new(&[
        ("src/Configuration/Configuration.mdo", Some(&conf)),
        ("src/Roles/Кладовщик/Кладовщик.mdo", Some(&role)),
        ("src/Roles/Кладовщик/Rights.rights", Some(&rights("Use"))),
        ("src/Reports/Продажи/Продажи.mdo", Some(&report)),
        (
            "src/Reports/Продажи/Templates/Схема/Template.dcs",
            Some(&own),
        ),
        (
            "old/src/CommonModules/Прежний/Прежний.mdo",
            Some(&mdo("CommonModule", "Прежний", "")),
        ),
        ("old/src/Reports/Продажи/Продажи.mdo", Some(&report)),
    ]);
    let granted = "SELECT COUNT(*) FROM role_rights WHERE right_name = 'Use'";
    assert_eq!(p.count(granted), 1);
    const OLD_RIGHTS: &str = "old/src/Roles/Кладовщик/Rights.rights";
    const OLD_SCHEMA: &str = "old/src/Reports/Продажи/Templates/Схема/Template.dcs";
    p.edit(
        "права и схема вне проекта",
        &[
            (OLD_RIGHTS, Some(&rights("View"))),
            (OLD_SCHEMA, Some(&other)),
        ],
    );
    p.edit(
        "права и схема вне проекта удалены",
        &[(OLD_RIGHTS, None), (OLD_SCHEMA, None)],
    );
    assert_eq!(p.count(granted), 1);
    p.edit(
        "модуль вне проекта",
        &[(
            "old/src/CommonModules/Прежний/Module.bsl",
            Some("Процедура Проверить() Экспорт\nКонецПроцедуры\n"),
        )],
    );
}

/// Копия модуля проекта в посторонней папке не подменяет его строку в перечне, а
/// удаление копии её не убирает.
#[test]
fn edt_same_named_module_outside_projects() {
    let mdo = |kind: &str, name: &str| {
        format!(
            "<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{name}\">\
             <name>{name}</name></mdclass:{kind}>"
        )
    };
    let module = mdo("CommonModule", "Общий");
    let code = "Процедура Проверить() Экспорт\nКонецПроцедуры\n";
    let mut p = Project::new(&[
        (
            "src/Configuration/Configuration.mdo",
            Some(&mdo("Configuration", "Конф")),
        ),
        ("src/CommonModules/Общий/Общий.mdo", Some(&module)),
        ("src/CommonModules/Общий/Module.bsl", Some(code)),
        ("old/src/CommonModules/Общий/Общий.mdo", Some(&module)),
    ]);
    let own = "SELECT COUNT(*) FROM metadata_modules \
               WHERE code_path = 'src/CommonModules/Общий/Module.bsl'";
    assert_eq!(p.count(own), 1);
    const COPY: &str = "old/src/CommonModules/Общий/Module.bsl";
    p.edit("копия модуля", &[(COPY, Some(code))]);
    assert_eq!(p.count(own), 1);
    p.edit("копия удалена", &[(COPY, None)]);
    assert_eq!(p.count(own), 1);
}

/// Объект убран из состава, а его модули остались: слова процедур теряют его
/// синоним. Повреждённая схема компоновки не держит прежних строк.
#[test]
fn unlisted_object_and_broken_schema() {
    let mut p = project();
    let without = configuration(&LISTED.replace("<Catalog>Товары</Catalog>", ""));
    p.edit("убран из состава", &[("Configuration.xml", Some(&without))]);
    p.edit(
        "возвращён в состав",
        &[("Configuration.xml", Some(&configuration(LISTED)))],
    );
    let file = "Reports/Отчет/Templates/Схема/Ext/Template.xml";
    let whole = schema("Справочник.Товары");
    let broken = whole.replace("</query>", "");
    p.edit("схема повреждена", &[(file, Some(&broken))]);
    p.edit("схема исправлена", &[(file, Some(&whole))]);
}

/// Файл содержимого макета EDT сменился файлом другого вида: новый файл и удаление
/// прежнего приходят одной пачкой, и удаление не стирает уже записанную схему.
#[test]
fn edt_template_content_replaced_by_another_kind() {
    const TEXT: &str = "src/Reports/Продажи/Templates/Схема/Template.txt";
    const SCHEMA: &str = "src/Reports/Продажи/Templates/Схема/Template.dcs";
    let mdo = |kind: &str, name: &str, body: &str| {
        format!(
            "<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{name}\">\
             <name>{name}</name>{body}</mdclass:{kind}>"
        )
    };
    let conf = mdo("Configuration", "Конф", "");
    let report = mdo(
        "Report",
        "Продажи",
        "<templates uuid=\"t\"><name>Схема</name>\
         <templateType>DataCompositionSchema</templateType></templates>",
    );
    let (whole, edited) = (schema("Справочник.Товары"), schema("Документ.Заказ"));
    let mut p = Project::new(&[
        ("src/Configuration/Configuration.mdo", Some(&conf)),
        ("src/Reports/Продажи/Продажи.mdo", Some(&report)),
        (TEXT, Some("Текст")),
    ]);
    let queries = "SELECT COUNT(*) FROM data_links WHERE link_kind = 'dcs_query'";
    p.edit(
        "схема вместо текста",
        &[(TEXT, None), (SCHEMA, Some(&whole))],
    );
    assert_eq!(p.count(queries), 1);
    p.edit(
        "текст вместо схемы",
        &[(SCHEMA, None), (TEXT, Some("Текст"))],
    );
    assert_eq!(p.count(queries), 0);
    p.edit(
        "макета нет в описании",
        &[
            (
                "src/Reports/Продажи/Продажи.mdo",
                Some(&mdo("Report", "Продажи", "")),
            ),
            (TEXT, None),
            (SCHEMA, Some(&whole)),
        ],
    );
    p.edit("правка вне описания", &[(SCHEMA, Some(&edited))]);
}

/// #176, случай 1: описи нет в индексе файлов, но её удаление убирает версии модулей.
#[test]
fn dump_info_removed() {
    let info = "ConfigDumpInfo.xml";
    let mut p = Project::new(&[
        (
            "Configuration.xml",
            Some(&configuration("<Catalog>Товары</Catalog>")),
        ),
        (info, Some(&dump_info(&["Catalog.Товары"], "a1"))),
        (CATALOG, Some(&catalog("Catalog.Товары", "Номенклатура"))),
        (CATALOG_MODULE, Some(SHARED_BODY)),
    ]);
    p.edit("опись удалена", &[(info, None)]);
    let reads = |path: &str| BslLanguageProcessor::new().reads_unindexed_file(Path::new(path));
    assert!(reads("base/ConfigDumpInfo.xml"));
    assert!(!reads("base/.code-index/index.db-wal"));
}

/// #176, случай 2: `Configuration.xml` области исчез и вернулся. Единственное описание
/// тоже: без него от слоя метаданных ничего не остаётся.
#[test]
fn configuration_descriptor_removed_and_returned() {
    const MAIN: &str = "base/Configuration.xml";
    const EXTENSION: &str = "extensions/Доработка/Configuration.xml";
    let goods = configuration("<Catalog>Товары</Catalog>");
    let prices = configuration("<Catalog>Цены</Catalog>");
    let link = "<Attribute uuid=\"a\"><Properties><Name>Товар</Name><Type>\
         <v8:Type>cfg:CatalogRef.Товары</v8:Type></Type></Properties></Attribute>";
    let module = "extensions/Доработка/Catalogs/Цены/Ext/ObjectModule.bsl";
    let mut p = Project::new(&[
        (MAIN, Some(&goods)),
        (
            "base/Catalogs/Товары.xml",
            Some(&catalog("1", "Номенклатура")),
        ),
        (EXTENSION, Some(&prices)),
        (
            "extensions/Доработка/Catalogs/Цены.xml",
            Some(&object("Catalog", "Цены", "2", "", link)),
        ),
        (module, Some(SHARED_BODY)),
    ]);
    let rows = "SELECT (SELECT COUNT(*) FROM data_links) + (SELECT COUNT(*) FROM metadata_modules)";
    assert_eq!(p.count(rows), 2);
    p.edit("описания расширения нет", &[(EXTENSION, None)]);
    assert_eq!(p.count(rows), 0);
    p.edit(
        "описание расширения вернулось",
        &[(EXTENSION, Some(&prices))],
    );
    assert_eq!(p.count(rows), 2);
    p.edit("описаний не осталось", &[(EXTENSION, None), (MAIN, None)]);
    assert_eq!(p.count("SELECT COUNT(*) FROM metadata_objects"), 0);
    p.edit(
        "описания вернулись",
        &[(EXTENSION, Some(&prices)), (MAIN, Some(&goods))],
    );
    assert_eq!(p.count(rows), 2);
}

/// #176, случай 3: верхнюю подсистему ведёт состав, вложенные — папка.
#[test]
fn unlisted_subsystem_is_not_an_object() {
    let conf = "Configuration.xml";
    let mut p = Project::new(&[
        (conf, Some(&configuration("<Subsystem>Склад</Subsystem>"))),
        (
            "Subsystems/Склад.xml",
            Some(&object("Subsystem", "Склад", "1", "", "")),
        ),
        (NESTED, Some(&object("Subsystem", "Виды", "2", "", ""))),
    ]);
    let top = "SELECT COUNT(*) FROM metadata_objects WHERE full_name = 'Subsystem.Склад'";
    assert_eq!(p.count(top), 1);
    p.edit("убрана из состава", &[(conf, Some(&configuration("")))]);
    assert_eq!(p.count(top), 0);
    assert_eq!(p.count("SELECT COUNT(*) FROM metadata_objects"), 1);
}

/// #176, случаи 4 и 5: права роли EDT переживают удаление её описания, а от объекта с
/// оборванным описанием ничего не остаётся.
#[test]
fn edt_role_rights_and_broken_descriptor() {
    const ROLE: &str = "src/Roles/Кладовщик/Кладовщик.mdo";
    const RIGHTS: &str = "src/Roles/Кладовщик/Rights.rights";
    const STOCK: &str = "src/CommonModules/Склад/Склад.mdo";
    let role = "<mdclass:Role xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"r\">\
         <name>Кладовщик</name></mdclass:Role>";
    let rights = "<Rights xmlns=\"http://v8.1c.ru/8.2/roles\"><object><name>Catalog.Товары</name>\
         <right><name>Read</name><value>true</value></right></object></Rights>";
    let files = edt_project("src/");
    let mut edits = as_edits(&files);
    edits.extend([(ROLE, Some(role)), (RIGHTS, Some(rights))]);
    let whole = edits.iter().find(|(path, _)| *path == STOCK).unwrap().1;
    let mut p = Project::new(&edits);
    p.edit("описание роли удалено", &[(ROLE, None)]);
    assert_eq!(p.count("SELECT COUNT(*) FROM role_rights"), 1);
    p.edit("описание роли вернулось", &[(ROLE, Some(role))]);
    p.edit("права удалены", &[(RIGHTS, None)]);
    assert_eq!(p.count("SELECT COUNT(*) FROM role_rights"), 0);

    p.edit(
        "описание модуля оборвано",
        &[(STOCK, Some("<mdclass:CommonModule"))],
    );
    let known = "SELECT COUNT(*) FROM metadata_objects WHERE full_name = 'CommonModule.Склад'";
    assert_eq!(p.count(known), 0);
    p.edit("описание модуля дописано", &[(STOCK, whole)]);
    assert_eq!(p.count(known), 1);
}

/// #176, случаи 5 и 6: вид макета берётся из описания. Оборвано описание — схемы нет;
/// лишний файл содержимого другого вида схему не закрывает.
#[test]
fn template_content_follows_descriptor() {
    let conf = configuration("<Report>Отчет</Report>");
    let whole = template("Template", "Схема");
    let descriptor = "Reports/Отчет/Templates/Схема.xml";
    let content = "Reports/Отчет/Templates/Схема/Ext/Template.xml";
    let extra = "Reports/Отчет/Templates/Схема/Ext/Template.txt";
    let mut p = Project::new(&[
        ("Configuration.xml", Some(&conf)),
        (REPORT, Some(&object("Report", "Отчет", "1", "", ""))),
        (descriptor, Some(&whole)),
        (content, Some(&schema("Справочник.Товары"))),
        (extra, Some("Текст")),
    ]);
    let schemas = "SELECT COUNT(*) FROM dcs_schemas";
    assert_eq!(p.count(schemas), 1);
    p.edit(
        "описание оборвано вместе с правкой схемы",
        &[
            (descriptor, Some("<MetaDataObject><Template")),
            (content, Some(&schema("Справочник.Цены"))),
        ],
    );
    assert_eq!(p.count(schemas), 0);
    p.edit("описание целое", &[(descriptor, Some(&whole))]);
    assert_eq!(p.count(schemas), 1);
    p.edit("схемы нет, остался текст", &[(content, None)]);
    assert_eq!(p.count(schemas), 0);
}

/// Правка объекта EDT пересчитывает обработчики только его форм: рёбра остальных не
/// трогаются (на большой конфигурации пересчёт всех форм занимал минуту).
#[test]
fn edt_object_edit_keeps_edges_of_other_forms() {
    let form = |handler: &str| {
        format!(
            "<form:Form xmlns:form=\"http://g5.1c.ru/v8/dt/form\"><handlers>\
             <event>OnOpen</event><name>{handler}</name></handlers></form:Form>"
        )
    };
    let body = "Процедура ПриОткрытии()\nКонецПроцедуры\nПроцедура Иначе()\nКонецПроцедуры\n";
    const GOODS: &str = "src/Catalogs/Товары/Товары.mdo";
    const FORM: &str = "src/Catalogs/Товары/Forms/Форма/Form.form";
    const MODULE: &str = "src/Catalogs/Товары/Forms/Форма/Module.bsl";
    let mdo = |kind: &str, name: &str, body: &str| {
        format!(
            "<mdclass:{kind} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"{name}\">\
             <name>{name}</name>{body}</mdclass:{kind}>"
        )
    };
    let goods = |comment: &str| {
        let forms = "<forms uuid=\"f\"><name>Форма</name></forms>";
        mdo("Catalog", "Товары", &format!("{comment}{forms}"))
    };
    let mut p = Project::new(&[
        (
            "src/Configuration/Configuration.mdo",
            Some(&mdo("Configuration", "Конф", "")),
        ),
        (GOODS, Some(&goods(""))),
        (FORM, Some(&form("ПриОткрытии"))),
        (MODULE, Some(body)),
        (
            "src/CommonForms/Общая/Общая.mdo",
            Some(&mdo("CommonForm", "Общая", "")),
        ),
        (
            "src/CommonForms/Общая/Form.form",
            Some(&form("ПриОткрытии")),
        ),
        ("src/CommonForms/Общая/Module.bsl", Some(body)),
    ]);
    let other = "SELECT id FROM proc_call_graph WHERE call_type = 'form_event' \
         AND caller_proc_key LIKE 'form::CommonForms.Общая::%'";
    let before = p.count(other);
    p.edit(
        "описание справочника",
        &[(GOODS, Some(&goods("<comment>правка</comment>")))],
    );
    p.edit("другой обработчик", &[(FORM, Some(&form("Иначе")))]);
    p.edit("процедуры не стало", &[(MODULE, Some(""))]);
    p.edit("процедура вернулась", &[(MODULE, Some(body))]);
    p.edit("формы не стало", &[(FORM, None), (MODULE, None)]);
    p.edit("справочника не стало", &[(GOODS, None)]);
    assert_eq!(p.count(other), before);
}
