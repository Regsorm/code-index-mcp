// Обратный индекс использований объектов метаданных 1С В КОДЕ (`.bsl`).
//
// В отличие от `data_links` (декларативные ссылки из XML-метаданных) и
// `proc_call_graph` (граф вызовов процедур), эта таблица — КОД-производная:
// «где в коде упоминается объект X». Лёгкий source-aware regex-слой, порт
// логики rlm-tools-bsl (`_extract_code_usages` / `_scan_module`).
//
// Ловит обращения к объектам метаданных:
//   * `manager`  — обращение к менеджеру коллекции `Документы.X` / `Documents.X`
//     (ищется в РЕАЛЬНОМ коде: строковые литералы и комментарии вырезаны,
//     включая многострочные литералы), в том числе по имени в скобках
//     `Документы["X"]` (#167);
//   * `ref_type` — тип-ссылка в строковом литерале: `"ДокументСсылка.X"` (RU)
//     либо `"DocumentRef.X"` (EN);
//   * `query`    — путь метаданных в строковом литерале (текст запроса):
//     `Документ.X` и `Документ.X.Товары` (3-й сегмент = имя ТЧ → `member_path`).
//
// Ветки `template_call*`, `common_picture`, `style_item`,
// `common_module_via_literal` разбирает [`extract_extra_usages`]: они
// пересекаются с базовым разбором по входу (тот же вызов `ПолучитьМакет`), и
// один вызов не должен попасть в один набор дважды. Индексатор складывает оба
// набора через [`extract_code_usages_for_index`], потребители фильтруют по
// `usage_kind`.
//   * `template_call`       — `ПолучитьМакет("Имя")`: имя макета в литерале
//     (аргумент — ОДИН строковый литерал). Владелец разрешается при индексации
//     по пути модуля: `object_ref = "<Владелец>.Template.<Имя>"`. Без владельца
//     (общий модуль) строка остаётся парой `object_ref = "Template"`,
//     `member_path = Some(имя макета)`.
//   * `common_template_call` — `ПолучитьОбщийМакет("Имя")`: общий макет
//     разрешается всегда, `object_ref = "CommonTemplate.<Имя>"`.
//   * `template_call_via_manager` — метод-форма `Справочники.X.ПолучитьМакет("Y")`
//     (и EN-коллекции `Catalogs.X`): приёмник — менеджер коллекции из
//     [`manager_map`], владелец макета известен сразу, без резолва по файлу:
//     `object_ref = "<canonical>.<ВторойИдент>"` (например `Catalog.X`),
//     `member_path = Some("Y")`.
//   * `template_call_via_receiver` — метод-форма с приёмником-выражением
//     (`ПолучитьМакетОбъекта(Ссылка).ПолучитьМакет("Y")`) или нераспознанным
//     идентификатором: из приёмника владельца не вывести, и при известном
//     владельце модуля макет приписывается ему — `object_ref =
//     "<Владелец>.Template.<Имя>"` (вид остаётся счётчиком таких мест);
//     без владельца (общий модуль) — пара `object_ref = "Template"`.
//   * `template_call_non_literal` — вызов макета с НЕРАСПОЗНАННОЙ целью
//     (`ПолучитьМакет(Выражение)`, склейка, второй аргумент): имя макета не
//     записано, `object_ref` = владелец модуля (или менеджер-приёмник),
//     `member_path = None`. Маркер означает «у этого владельца макет берут по
//     имени, собранному в рантайме»;
//   * `common_picture` — обращение к общей библиотеке картинок в коде
//     (`БиблиотекаКартинок.X` / `PictureLibrary.X`) и ссылка в XML форм
//     (`CommonPicture.X`): `object_ref = "CommonPicture.X"`.
//   * `style_item` — обращение к элементу стиля в коде (`ЦветаСтиля.X`,
//     `ШрифтыСтиля.X`) и ссылка `style:X` в XML: `object_ref = "StyleItem.X"`.
//   * `common_module_via_literal` — строковый доступ к общему модулю
//     `ОбщийМодуль("Имя")` (EN: `CommonModule("Имя")`), в том числе через
//     модуль — `ОбщегоНазначения.ОбщийМодуль("Имя")` (#149): `object_ref =
//     "CommonModule.<Имя>"`. Это обращение к САМОМУ объекту `CommonModule`;
//     вызов его метода через переменную (`М = ОбщийМодуль("Имя"); М.Метод()`)
//     адресует граф вызовов (`index_extras/module_variables.rs`).
//
// Что НЕ ловит (осознанно): доступ через локальные переменные
// (`Док = Документы.X; Док.Товары`) — нужен type inference, вне охвата.
// Также не индексируются формы, перечисленные непокрытыми в описании `bsl_sql`:
// нелитеральный аргумент (переменная/склейка/второй аргумент), `template_call_multiline` (вызов с
// переносом строки до литерала), `common_module_via_qualified_or_expression`
// (`ОбщийМодуль(Выражение)`),
// `common_module_calls_via_*` (вызов метода через переменную адресует граф
// вызовов, см. `common_module_via_literal`).
//
// Русские формы множественного числа/типов нерегулярны (РегистрСведений →
// РегистрыСведений, Обработка → Обработки) — задаются явной таблицей, не правилом.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// Одно обращение к объекту метаданных в коде.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeUsage {
    /// Канонический объект: `Document.РеализацияТоваровУслуг`.
    pub object_ref: String,
    /// `object_ref.to_lowercase()` — для индексного поиска без UDF (кириллица).
    pub object_ref_key: String,
    /// Имя ТЧ для `query` (3-й сегмент пути), имя макета для `template_call` /
    /// `common_template_call`, иначе `None`.
    pub member_path: Option<String>,
    /// Вид обращения: `manager` | `ref_type` | `query` | `template_call` |
    /// `common_template_call` | `template_call_via_manager` |
    /// `template_call_via_receiver` | `common_module_via_literal` |
    /// `form_via_literal` | `predefined_via_literal` | `data_lock_via_literal` |
    /// `full_name_via_literal`.
    pub usage_kind: &'static str,
    /// Номер строки в модуле (1-based).
    pub line: usize,
}

/// Описание форм одной категории метаданных, адресуемой в коде.
struct MetaForm {
    /// Канонический префикс без точки: `Document`.
    canonical: &'static str,
    ru_singular: &'static str,
    ru_plural: &'static str,
    en_singular: &'static str,
    // en_plural выводится как en_singular+"s" не всегда — храним явно.
    en_plural: &'static str,
    /// RU-формы тип-ссылок (`ДокументСсылка`, `ДокументОбъект`, …) без точки.
    reftypes: &'static [&'static str],
}

// Единый источник истины. Порт `_RU_META_FORMS` из rlm. Только категории,
// адресуемые через менеджер коллекции в коде; чисто метаданные-объекты
// (Subsystem, Role, …) сюда не входят — в коде так не обращаются.
const META_FORMS: &[MetaForm] = &[
    MetaForm {
        canonical: "Catalog",
        ru_singular: "Справочник",
        ru_plural: "Справочники",
        en_singular: "Catalog",
        en_plural: "Catalogs",
        reftypes: &[
            "СправочникСсылка",
            "СправочникОбъект",
            "СправочникМенеджер",
            "СправочникСписок",
            "СправочникВыборка",
            "СправочникТабличнаяЧасть",
            "СправочникТабличнаяЧастьСтрока",
        ],
    },
    MetaForm {
        canonical: "Document",
        ru_singular: "Документ",
        ru_plural: "Документы",
        en_singular: "Document",
        en_plural: "Documents",
        reftypes: &[
            "ДокументСсылка",
            "ДокументОбъект",
            "ДокументМенеджер",
            "ДокументСписок",
            "ДокументВыборка",
            "ДокументТабличнаяЧасть",
            "ДокументТабличнаяЧастьСтрока",
        ],
    },
    MetaForm {
        canonical: "Enum",
        ru_singular: "Перечисление",
        ru_plural: "Перечисления",
        en_singular: "Enum",
        en_plural: "Enums",
        reftypes: &[
            "ПеречислениеСсылка",
            "ПеречислениеМенеджер",
            "ПеречислениеСписок",
        ],
    },
    MetaForm {
        canonical: "InformationRegister",
        ru_singular: "РегистрСведений",
        ru_plural: "РегистрыСведений",
        en_singular: "InformationRegister",
        en_plural: "InformationRegisters",
        reftypes: &[
            "РегистрСведенийЗапись",
            "РегистрСведенийКлючЗаписи",
            "РегистрСведенийМенеджер",
            "РегистрСведенийМенеджерЗаписи",
            "РегистрСведенийНаборЗаписей",
            "РегистрСведенийСписок",
            "РегистрСведенийВыборка",
        ],
    },
    MetaForm {
        canonical: "AccumulationRegister",
        ru_singular: "РегистрНакопления",
        ru_plural: "РегистрыНакопления",
        en_singular: "AccumulationRegister",
        en_plural: "AccumulationRegisters",
        reftypes: &[
            "РегистрНакопленияЗапись",
            "РегистрНакопленияКлючЗаписи",
            "РегистрНакопленияМенеджер",
            "РегистрНакопленияНаборЗаписей",
            "РегистрНакопленияСписок",
            "РегистрНакопленияВыборка",
        ],
    },
    MetaForm {
        canonical: "AccountingRegister",
        ru_singular: "РегистрБухгалтерии",
        ru_plural: "РегистрыБухгалтерии",
        en_singular: "AccountingRegister",
        en_plural: "AccountingRegisters",
        reftypes: &[
            "РегистрБухгалтерииЗапись",
            "РегистрБухгалтерииКлючЗаписи",
            "РегистрБухгалтерииМенеджер",
            "РегистрБухгалтерииНаборЗаписей",
            "РегистрБухгалтерииСписок",
            "РегистрБухгалтерииВыборка",
        ],
    },
    MetaForm {
        canonical: "CalculationRegister",
        ru_singular: "РегистрРасчета",
        ru_plural: "РегистрыРасчета",
        en_singular: "CalculationRegister",
        en_plural: "CalculationRegisters",
        reftypes: &[
            "РегистрРасчетаЗапись",
            "РегистрРасчетаКлючЗаписи",
            "РегистрРасчетаМенеджер",
            "РегистрРасчетаНаборЗаписей",
            "РегистрРасчетаСписок",
            "РегистрРасчетаВыборка",
        ],
    },
    MetaForm {
        canonical: "ChartOfCharacteristicTypes",
        ru_singular: "ПланВидовХарактеристик",
        ru_plural: "ПланыВидовХарактеристик",
        en_singular: "ChartOfCharacteristicTypes",
        en_plural: "ChartsOfCharacteristicTypes",
        reftypes: &[
            "ПланВидовХарактеристикСсылка",
            "ПланВидовХарактеристикОбъект",
            "ПланВидовХарактеристикМенеджер",
            "ПланВидовХарактеристикСписок",
            "ПланВидовХарактеристикВыборка",
            "ПланВидовХарактеристикТабличнаяЧасть",
            "ПланВидовХарактеристикТабличнаяЧастьСтрока",
        ],
    },
    MetaForm {
        canonical: "ChartOfAccounts",
        ru_singular: "ПланСчетов",
        ru_plural: "ПланыСчетов",
        en_singular: "ChartOfAccounts",
        en_plural: "ChartsOfAccounts",
        reftypes: &[
            "ПланСчетовСсылка",
            "ПланСчетовОбъект",
            "ПланСчетовМенеджер",
            "ПланСчетовСписок",
            "ПланСчетовВыборка",
            "ПланСчетовТабличнаяЧасть",
            "ПланСчетовТабличнаяЧастьСтрока",
        ],
    },
    MetaForm {
        canonical: "ChartOfCalculationTypes",
        ru_singular: "ПланВидовРасчета",
        ru_plural: "ПланыВидовРасчета",
        en_singular: "ChartOfCalculationTypes",
        en_plural: "ChartsOfCalculationTypes",
        reftypes: &[
            "ПланВидовРасчетаСсылка",
            "ПланВидовРасчетаОбъект",
            "ПланВидовРасчетаМенеджер",
            "ПланВидовРасчетаСписок",
            "ПланВидовРасчетаВыборка",
            "ПланВидовРасчетаТабличнаяЧасть",
            "ПланВидовРасчетаТабличнаяЧастьСтрока",
        ],
    },
    MetaForm {
        canonical: "ExchangePlan",
        ru_singular: "ПланОбмена",
        ru_plural: "ПланыОбмена",
        en_singular: "ExchangePlan",
        en_plural: "ExchangePlans",
        reftypes: &[
            "ПланОбменаСсылка",
            "ПланОбменаОбъект",
            "ПланОбменаМенеджер",
            "ПланОбменаСписок",
            "ПланОбменаВыборка",
            "ПланОбменаТабличнаяЧасть",
            "ПланОбменаТабличнаяЧастьСтрока",
        ],
    },
    MetaForm {
        canonical: "BusinessProcess",
        ru_singular: "БизнесПроцесс",
        ru_plural: "БизнесПроцессы",
        en_singular: "BusinessProcess",
        en_plural: "BusinessProcesses",
        reftypes: &[
            "БизнесПроцессСсылка",
            "БизнесПроцессОбъект",
            "БизнесПроцессМенеджер",
            "БизнесПроцессСписок",
            "БизнесПроцессВыборка",
            "БизнесПроцессТабличнаяЧасть",
            "БизнесПроцессТабличнаяЧастьСтрока",
        ],
    },
    MetaForm {
        canonical: "Task",
        ru_singular: "Задача",
        ru_plural: "Задачи",
        en_singular: "Task",
        en_plural: "Tasks",
        reftypes: &[
            "ЗадачаСсылка",
            "ЗадачаОбъект",
            "ЗадачаМенеджер",
            "ЗадачаСписок",
            "ЗадачаВыборка",
            "ЗадачаТабличнаяЧасть",
            "ЗадачаТабличнаяЧастьСтрока",
        ],
    },
    MetaForm {
        canonical: "Report",
        ru_singular: "Отчет",
        ru_plural: "Отчеты",
        en_singular: "Report",
        en_plural: "Reports",
        reftypes: &[
            "ОтчетОбъект",
            "ОтчетМенеджер",
            "ОтчетТабличнаяЧасть",
            "ОтчетТабличнаяЧастьСтрока",
        ],
    },
    MetaForm {
        canonical: "DataProcessor",
        ru_singular: "Обработка",
        ru_plural: "Обработки",
        en_singular: "DataProcessor",
        en_plural: "DataProcessors",
        reftypes: &[
            "ОбработкаОбъект",
            "ОбработкаМенеджер",
            "ОбработкаТабличнаяЧасть",
            "ОбработкаТабличнаяЧастьСтрока",
        ],
    },
    MetaForm {
        canonical: "Constant",
        ru_singular: "Константа",
        ru_plural: "Константы",
        en_singular: "Constant",
        en_plural: "Constants",
        reftypes: &["КонстантаМенеджер", "КонстантаМенеджерЗначения"],
    },
    MetaForm {
        canonical: "DocumentJournal",
        ru_singular: "ЖурналДокументов",
        ru_plural: "ЖурналыДокументов",
        en_singular: "DocumentJournal",
        en_plural: "DocumentJournals",
        reftypes: &[
            "ЖурналДокументовМенеджер",
            "ЖурналДокументовСписок",
            "ЖурналДокументовВыборка",
        ],
    },
    MetaForm {
        canonical: "Sequence",
        ru_singular: "Последовательность",
        ru_plural: "Последовательности",
        en_singular: "Sequence",
        en_plural: "Sequences",
        reftypes: &[
            "ПоследовательностьМенеджер",
            "ПоследовательностьНаборЗаписей",
            "ПоследовательностьКлючЗаписи",
            "ПоследовательностьЗапись",
        ],
    },
    MetaForm {
        canonical: "FilterCriterion",
        ru_singular: "КритерийОтбора",
        ru_plural: "КритерииОтбора",
        en_singular: "FilterCriterion",
        en_plural: "FilterCriteria",
        reftypes: &["КритерийОтбораМенеджер", "КритерийОтбораСписок"],
    },
];

/// Пары (форма-обращения-в-коде → имя-папки-метаданных) для резолва менеджер-
/// вызовов `Коллекция.Объект.Метод` → `<Папка>/<Объект>/Ext/ManagerModule.bsl`
/// (Tier D в index_extras). Обе формы обращения — RU (`Справочники`) и EN
/// (`Catalogs`) — ведут в одну папку выгрузки (en_plural). Регистр сохраняем как
/// в выгрузке/коде (SQLite lower() не лоуэркейсит кириллицу — сравнение точное).
pub(crate) fn collection_folder_pairs() -> Vec<(&'static str, &'static str)> {
    let mut v = Vec::with_capacity(META_FORMS.len() * 2);
    for f in META_FORMS {
        v.push((f.ru_plural, f.en_plural));
        v.push((f.en_plural, f.en_plural));
    }
    v
}

/// Суффиксы EN-форм тип-ссылок (`DocumentRef`, `CatalogObject`, …). Сверх-набор:
/// несуществующие комбинации (`CatalogRecordSet`) не навредят — они просто не
/// встретятся в коде.
const EN_REF_SUFFIXES: &[&str] = &[
    "Ref",
    "Object",
    "Manager",
    "List",
    "Selection",
    "RecordSet",
    "RecordKey",
    "Record",
];

/// Суффиксы тип-ссылок, которые есть не у всех видов: английская форма
/// (`InformationRegisterRecordManager`, `CatalogTabularSection`) попадает в
/// карту только у вида, где в `reftypes` есть русская пара
/// (`РегистрСведенийМенеджерЗаписи`). Иначе `DocumentRecordManager.Order` или
/// `EnumValueManager.Color` в строке читались бы как ссылка.
const EN_REF_SUFFIXES_BY_RU: &[(&str, &str)] = &[
    ("МенеджерЗаписи", "RecordManager"),
    ("МенеджерЗначения", "ValueManager"),
    ("ТабличнаяЧасть", "TabularSection"),
    ("ТабличнаяЧастьСтрока", "TabularSectionRow"),
];

/// lower(множественная форма) → канонический префикс (только `manager`).
fn manager_map() -> &'static HashMap<String, &'static str> {
    static M: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    M.get_or_init(|| {
        let mut m = HashMap::new();
        for f in META_FORMS {
            m.insert(f.ru_plural.to_lowercase(), f.canonical);
            m.insert(f.en_plural.to_lowercase(), f.canonical);
        }
        m
    })
}

/// Глобальные свойства-«библиотеки» платформы, из которых берутся элементы
/// стиля и картинки. Обращение `<Коллекция>.<Имя>` в коде адресует объект
/// метаданных ФИКСИРОВАННОГО типа (в отличие от менеджеров коллекций
/// [`META_FORMS`], где тип выводится из имени коллекции):
///
///   * `БиблиотекаКартинок` (RU) / `PictureLibrary` (EN) и EN-форма
///     метаданного `CommonPicture` → `CommonPicture.<Имя>`;
///   * `ЦветаСтиля` / `StyleColors`, `ШрифтыСтиля` / `StyleFonts`,
///     `РамкиСтиля` / `StyleBorders` → `StyleItem.<Имя>`.
///
/// На проверенной выгрузке (prod3) реально встречаются только RU-формы
/// `БиблиотекаКартинок` и `ЦветаСтиля`/`ШрифтыСтиля`; EN-формы добавлены по
/// имени свойства глобального контекста и безвредны, если не встречаются.
/// Единственная форма с неподтверждённым написанием (`colorsstyle`) убрана
/// (E7): в платформе свойство цвета стиля называется `StyleColors` (совр.
/// справка), написания `ColorsStyle` нет ни в одной из проверяемых выгрузок.
/// Значение — `(канонический префикс объекта, usage_kind)`.
fn global_object_map() -> &'static HashMap<String, (&'static str, &'static str)> {
    static M: OnceLock<HashMap<String, (&'static str, &'static str)>> = OnceLock::new();
    M.get_or_init(|| {
        let mut m = HashMap::new();
        for (form, canonical, kind) in [
            ("библиотекакартинок", "CommonPicture", "common_picture"),
            ("picturelibrary", "CommonPicture", "common_picture"),
            ("commonpicture", "CommonPicture", "common_picture"),
            ("цветастиля", "StyleItem", "style_item"),
            ("stylecolors", "StyleItem", "style_item"),
            ("шрифтыстиля", "StyleItem", "style_item"),
            ("stylefonts", "StyleItem", "style_item"),
            ("рамкистиля", "StyleItem", "style_item"),
            ("styleborders", "StyleItem", "style_item"),
        ] {
            m.insert(form.to_string(), (canonical, kind));
        }
        m
    })
}

/// lower(единственная форма) → канонический префикс (только `query`).
fn query_map() -> &'static HashMap<String, &'static str> {
    static M: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    M.get_or_init(|| {
        let mut m = HashMap::new();
        for f in META_FORMS {
            m.insert(f.ru_singular.to_lowercase(), f.canonical);
            m.insert(f.en_singular.to_lowercase(), f.canonical);
        }
        m
    })
}

/// Канонический префикс типа метаданных по RU/EN форме в единственном или
/// множественном числе (регистр неважен): `Документ`/`Document`, `Документы`/
/// `Documents` → `Document`. None — тип неизвестен (вызывающий оставляет имя как
/// есть).
///
/// Множественная форма — это имя папки выгрузки и менеджера коллекции. В ней
/// объект называют `metadata_forms.owner_full_name` и
/// `metadata_modules.object_name`, а связи, обращения и права хранятся в
/// единственном: без приведения имя, взятое из одной таблицы, давало по другим
/// молчаливый ноль. Источники — [`query_map`], [`manager_map`] и папки
/// выгрузки для типов без менеджера коллекции (`CommonModules`, `Roles`).
pub(crate) fn canonical_meta_type(meta_type: &str) -> Option<&'static str> {
    let key = meta_type.to_lowercase();
    // Внешних обработок нет в составе конфигурации, поэтому нет и в общих картах.
    match key.as_str() {
        "externaldataprocessor"
        | "externaldataprocessors"
        | "внешняяобработка"
        | "внешниеобработки" => return Some("ExternalDataProcessor"),
        "externalreport"
        | "externalreports"
        | "внешнийотчет"
        | "внешнийотчёт"
        | "внешниеотчеты"
        | "внешниеотчёты" => return Some("ExternalReport"),
        _ => {}
    }
    query_map()
        .get(&key)
        .or_else(|| manager_map().get(&key))
        .copied()
        .or_else(|| crate::index_extras::meta_type_by_folder(meta_type))
}

#[cfg(test)]
pub(crate) fn has_manager_forms(kind: &str) -> bool {
    META_FORMS.iter().any(|f| f.canonical == kind)
}

/// Нормализует ссылку на объект вида `<Тип>.<Имя>` к каноническому английскому
/// типу в единственном числе: `Документ.РеализацияТоваровУслуг`,
/// `Documents.РеализацияТоваровУслуг` → `Document.РеализацияТоваровУслуг`.
/// В индексе типы хранятся только по-английски (`Document`/`Catalog`/…), поэтому
/// без нормализации запрос с русским префиксом не находит ничего. Неизвестный или
/// уже канонический тип, как и имя без точки, возвращаются без изменений.
pub(crate) fn normalize_object_ref(name: &str) -> std::borrow::Cow<'_, str> {
    use unicode_normalization::UnicodeNormalization;
    let normalized: String = name.nfc().collect();
    let value = crate::tools::with_english_kinds(&normalized).unwrap_or(normalized);
    if value == name {
        std::borrow::Cow::Borrowed(name)
    } else {
        std::borrow::Cow::Owned(value)
    }
}

/// Нормализует русский тип в строковых литералах произвольного SQL (для
/// `bsl_sql`): `'Документ.X'` → `'Document.X'`, `'Документы.X'` → `'Documents.X'`
/// (singular и plural, обе формы кавычек). В индексе типы только английские, поэтому
/// литерал с русским типом ничего не находит.
///
/// Заменяется русский тип в начале токена в кавычках. Суффикс сохраняется,
/// в том числе у составных имён, шаблонов `LIKE` и префиксов для `||`.
///
///   * текст внутри другого литерала — `body LIKE '%ОткрытьФорму("Документ.%'`
///     ищет русский тип в коде, и замена превращала такой поиск в ноль;
///   * комментарии SQL и имена в `[…]` и обратных кавычках.
///
/// Возвращает текст запроса и сделанные замены `(было, стало)` вместе с
/// кавычками: вызывающий показывает их в ответе, потому что по виду литерала
/// нельзя отличить ссылку на объект от вызова метода переменной
/// (`callee = 'Документ.Записать'`).
pub(crate) fn normalize_sql_object_refs(sql: &str) -> (String, Vec<(String, String)>) {
    rewrite_sql_literals(sql, |_, content, quote| {
        normalized_ref_literal(content).map(|text| format!("{quote}{text}{quote}"))
    })
}

/// Заменить в SQL строки и параметры: `rewrite` получает готовое начало запроса (в нём
/// можно сменить оператор), содержимое без кавычек и вид кавычки, а возвращает новый
/// токен целиком. У параметра (`?`, `?2`) вид `?`, содержимое — его номер или пусто.
/// Комментарии и имена в `[…]` не трогаются. Возвращает запрос и замены `(было, стало)`.
pub(crate) fn rewrite_sql_literals(
    sql: &str,
    mut rewrite: impl FnMut(&mut String, &str, char) -> Option<String>,
) -> (String, Vec<(String, String)>) {
    let mut out = String::with_capacity(sql.len());
    let mut replaced = Vec::new();
    let mut rest = sql;
    while let Some(ch) = rest.chars().next() {
        let len = match ch {
            '-' if rest.starts_with("--") => rest.find('\n').map_or(rest.len(), |i| i + 1),
            '/' if rest.starts_with("/*") => rest[2..].find("*/").map_or(rest.len(), |i| i + 4),
            '\'' | '"' => {
                let end = sql_quoted_len(rest, ch);
                let len = end.unwrap_or(rest.len());
                if let Some(normalized) =
                    end.and_then(|end| rewrite(&mut out, &rest[1..end - 1], ch))
                {
                    replaced.push((rest[..len].to_string(), normalized.clone()));
                    out.push_str(&normalized);
                    rest = &rest[len..];
                    continue;
                }
                len
            }
            '?' => {
                let digits = rest[1..].bytes().take_while(u8::is_ascii_digit).count();
                if let Some(token) = rewrite(&mut out, &rest[1..=digits], ch) {
                    replaced.push((rest[..=digits].to_string(), token.clone()));
                    out.push_str(&token);
                    rest = &rest[digits + 1..];
                    continue;
                }
                digits + 1
            }
            '`' => sql_quoted_len(rest, '`').unwrap_or(rest.len()),
            '[' => rest.find(']').map_or(rest.len(), |i| i + 1),
            other => other.len_utf8(),
        };
        out.push_str(&rest[..len]);
        rest = &rest[len..];
    }
    (out, replaced)
}

/// Длина в байтах токена SQL в кавычках `quote`, с которого начинается `text`.
/// Удвоенная кавычка внутри — экранирование, токен на ней не кончается.
/// Незакрытый токен возвращает `None`.
fn sql_quoted_len(text: &str, quote: char) -> Option<usize> {
    let mut chars = text.char_indices().skip(1).peekable();
    while let Some((i, c)) = chars.next() {
        if c != quote {
            continue;
        }
        match chars.peek() {
            Some(&(_, next)) if next == quote => {
                chars.next();
            }
            _ => return Some(i + quote.len_utf8()),
        }
    }
    None
}

/// Литерал SQL с русским типом перед первой точкой в начале токена.
fn normalized_ref_literal(content: &str) -> Option<String> {
    static TYPES: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    let types = TYPES.get_or_init(|| {
        let mut m = HashMap::new();
        for f in META_FORMS {
            if f.ru_singular != f.en_singular {
                m.insert(f.ru_singular, f.en_singular);
            }
            if f.ru_plural != f.en_plural {
                m.insert(f.ru_plural, f.en_plural);
            }
        }
        m
    });
    let (ru, suffix) = content.split_once('.')?;
    let en = types.get(ru)?;
    Some(format!("{en}.{suffix}"))
}

/// lower(RU-форма тип-ссылки без точки) → канонический префикс (`ref_type`).
fn ru_reftype_map() -> &'static HashMap<String, &'static str> {
    static M: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    M.get_or_init(|| {
        let mut m = HashMap::new();
        for f in META_FORMS {
            for rt in f.reftypes {
                m.insert(rt.to_lowercase(), f.canonical);
            }
        }
        m
    })
}

/// lower(EN-форма тип-ссылки без точки) → канонический префикс (`ref_type`).
fn en_reftype_map() -> &'static HashMap<String, &'static str> {
    static M: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    M.get_or_init(|| {
        let mut m = HashMap::new();
        for f in META_FORMS {
            for suf in EN_REF_SUFFIXES {
                m.insert(
                    format!("{}{}", f.en_singular, suf).to_lowercase(),
                    f.canonical,
                );
            }
            for (ru_suf, en_suf) in EN_REF_SUFFIXES_BY_RU {
                let ru = format!("{}{}", f.ru_singular, ru_suf);
                if f.reftypes.contains(&ru.as_str()) {
                    m.insert(
                        format!("{}{}", f.en_singular, en_suf).to_lowercase(),
                        f.canonical,
                    );
                }
            }
        }
        m
    })
}

/// `low` — тип табличной части или её строки (`…ТабличнаяЧасть[Строка]`,
/// `…TabularSection[Row]`), в нижнем регистре.
fn is_tabular_section_type(low: &str) -> bool {
    [
        "табличнаячасть",
        "табличнаячастьстрока",
        "tabularsection",
        "tabularsectionrow",
    ]
    .iter()
    .any(|suffix| low.ends_with(suffix))
}

/// В `content` есть `pair` (`Тип.Имя`) отдельным словом, без продолжения через точку.
/// Без учёта регистра, как и распознавание типа.
fn has_bare_pair(content: &str, pair: &str) -> bool {
    let content = content.to_lowercase();
    let pair = pair.to_lowercase();
    content.match_indices(pair.as_str()).any(|(at, _)| {
        let before = content[..at].chars().next_back();
        let after = content[at + pair.len()..].chars().next();
        let joined = |c: Option<char>| matches!(c, Some(c) if is_word(c) || c == '.');
        !joined(before) && !joined(after)
    })
}

/// Positions needed to tell a query alias from a type constructor argument.
/// The caller builds this index only when a literal uses a declared alias.
struct TypeArguments<'a> {
    chars: Vec<char>,
    conditions: &'a [Option<Condition>],
    preprocessor: Preprocessor,
    literals: Vec<usize>,
    statement_boundaries: Vec<usize>,
    calls: Vec<TypeCall>,
}

struct TypeCall {
    start: usize,
    end: usize,
    typed_args: usize,
}

impl<'a> TypeArguments<'a> {
    fn new(code: &str, conditions: &'a [Option<Condition>]) -> Self {
        let chars: Vec<_> = code.chars().collect();
        let preprocessor = Preprocessor::new(&chars);
        let mut literals = Vec::new();
        let mut statement_boundaries = Vec::new();
        let mut calls = Vec::new();
        let mut i = 0;
        while let Some(&c) = chars.get(i) {
            if !is_word(c) {
                match c {
                    STRING_MARKER => literals.push(i),
                    ';' => statement_boundaries.push(i),
                    _ => {}
                }
                i += 1;
                continue;
            }
            let start = i;
            while chars.get(i).is_some_and(|c| is_word(*c)) {
                i += 1;
            }
            // Avoid casing and allocating for unrelated identifiers.
            if !matches!(i - start, 3 | 4 | 11..=15) {
                continue;
            }
            let name: String = chars[start..i].iter().collect();
            let typed_args = match name.to_lowercase().as_str() {
                "тип" | "type" => 1,
                "описаниетипов" | "typedescription" => 3,
                "конецпроцедуры" | "endprocedure" | "конецфункции" | "endfunction" =>
                {
                    // The last statement of a routine may omit its semicolon.
                    statement_boundaries.push(start);
                    continue;
                }
                _ => continue,
            };
            calls.push(TypeCall {
                start,
                end: i,
                typed_args,
            });
        }
        Self {
            chars,
            conditions,
            preprocessor,
            literals,
            statement_boundaries,
            calls,
        }
    }

    /// Keep a reference if it survives preprocessing and is valid in every
    /// variant where it appears. Only a live alias requires a constructor.
    fn is_reference(&self, ordinal: usize, declarations: &[(usize, usize)]) -> bool {
        let Some(&literal) = self.literals.get(ordinal) else {
            return false;
        };
        let calls = &self.calls[..self.calls.partition_point(|call| call.start < literal)];
        let boundaries = &self.statement_boundaries
            [..self.statement_boundaries.partition_point(|&p| p < literal)];

        let mut assignments = Vec::new();
        let mut present = false;
        for _ in 0..MAX_VARIANT_STATES {
            let mut variant = Variant {
                preprocessor: &self.preprocessor,
                conditions: self.conditions,
                assignments: &assignments,
                active_branches: HashMap::new(),
            };
            match self.literal_variant(literal, declarations, calls, boundaries, &mut variant) {
                Ok(LiteralVariant::Alias) => return false,
                Ok(LiteralVariant::Reference) => present = true,
                Ok(LiteralVariant::Absent) => {}
                Err(symbol) => {
                    // Visit only decisions needed by this variant. A resolved
                    // condition can leave the other symbols unassigned.
                    assignments.push((symbol, false));
                    continue;
                }
            }
            while assignments.last().is_some_and(|&(_, value)| value) {
                assignments.pop();
            }
            let Some((_, value)) = assignments.last_mut() else {
                return present;
            };
            *value = true;
        }
        // Exhausting the state budget leaves the ownership unproven.
        false
    }

    fn literal_variant(
        &self,
        literal: usize,
        declarations: &[(usize, usize)],
        calls: &[TypeCall],
        boundaries: &[usize],
        variant: &mut Variant<'a, '_>,
    ) -> Result<LiteralVariant, ConditionSymbol<'a>> {
        if !variant.active(literal)? {
            return Ok(LiteralVariant::Absent);
        }
        for &(keyword, name) in declarations {
            if variant.active(self.literals[keyword])? && variant.active(self.literals[name])? {
                // Stop at the first statement terminator in this expansion.
                // Earlier calls in sibling blocks cannot own this literal.
                let mut separators = boundaries.iter().rev().peekable();
                for call in calls.iter().rev() {
                    while let Some(&&separator) = separators.peek() {
                        if separator < call.start {
                            break;
                        }
                        separators.next();
                        if variant.active(separator)? {
                            return Ok(LiteralVariant::Alias);
                        }
                    }
                    if self.call_owns_literal(call, literal, variant)? {
                        return Ok(LiteralVariant::Reference);
                    }
                }
                return Ok(LiteralVariant::Alias);
            }
        }
        Ok(LiteralVariant::Reference)
    }

    fn call_owns_literal(
        &self,
        call: &TypeCall,
        literal: usize,
        variant: &mut Variant<'a, '_>,
    ) -> Result<bool, ConditionSymbol<'a>> {
        if !variant.active(call.start)? {
            return Ok(false);
        }
        for i in (0..call.start).rev() {
            let c = self.chars[i];
            if !is_gap(c) && variant.active(i)? {
                if c == '.' {
                    return Ok(false);
                }
                break;
            }
        }

        let mut opened = false;
        let mut depth = 0usize;
        let mut arg = 1;
        let mut other = false;
        let mut owns_literal = false;
        for (i, &c) in self.chars.iter().enumerate().skip(call.end) {
            if is_gap(c) || !variant.active(i)? {
                continue;
            }
            if !opened {
                if c != '(' {
                    return Ok(false);
                }
                opened = true;
                continue;
            }
            if depth == 0 && matches!(c, ',' | ')' | ';') {
                if c == ';' {
                    break;
                }
                if i > literal && !owns_literal {
                    if other || arg > call.typed_args {
                        return Ok(false);
                    }
                    owns_literal = true;
                }
                if c == ')' {
                    return Ok(owns_literal);
                }
                if i < literal && arg == call.typed_args {
                    return Ok(false);
                }
                arg += 1;
                other = false;
                continue;
            }
            other |= i != literal;
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
        }
        Ok(false)
    }
}

/// Bound the work on expressions with genuinely independent decisions. This
/// can visit a full binary tree for 16 symbols, or far more short-circuited ones.
const MAX_VARIANT_STATES: usize = (1 << 17) - 1;

enum LiteralVariant {
    Absent,
    Reference,
    Alias,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConditionSymbol<'a> {
    Named(&'a str),
    Unparsed(usize),
}

struct Variant<'a, 'p> {
    preprocessor: &'p Preprocessor,
    conditions: &'a [Option<Condition>],
    assignments: &'p [(ConditionSymbol<'a>, bool)],
    active_branches: HashMap<usize, bool>,
}

impl<'a> Variant<'a, '_> {
    fn active(&mut self, position: usize) -> Result<bool, ConditionSymbol<'a>> {
        let branch = self.preprocessor.place(position);
        if branch == DELETED {
            return Ok(false);
        }
        let mut current = branch;
        let mut pending = Vec::new();
        let mut active = loop {
            if current == 0 {
                break true;
            }
            if let Some(&active) = self.active_branches.get(&current) {
                break active;
            }
            pending.push(current);
            current = self.preprocessor.parent(current);
        };
        for branch in pending.into_iter().rev() {
            // Conditions under a disabled parent cannot affect this variant.
            if active {
                active = self.selected(branch)?;
            }
            self.active_branches.insert(branch, active);
        }
        Ok(active)
    }

    fn selected(&self, branch: usize) -> Result<bool, ConditionSymbol<'a>> {
        let (block, candidate) = self.preprocessor.branches[branch - 1];
        for (i, &condition) in self.preprocessor.blocks[block].0[..=candidate]
            .iter()
            .enumerate()
        {
            let value = match self.conditions.get(condition) {
                Some(Some(condition)) => condition.eval(&|symbol| self.value(symbol)),
                _ => self.value(ConditionSymbol::Unparsed(condition)),
            }?;
            if value {
                return Ok(i == candidate);
            }
        }
        Ok(false)
    }

    fn value(&self, symbol: ConditionSymbol<'a>) -> Result<bool, ConditionSymbol<'a>> {
        self.assignments
            .iter()
            .find_map(|&(key, value)| (key == symbol).then_some(value))
            .ok_or(symbol)
    }
}

/// Блоки `#Если` модуля и место каждого символа `code` в них.
struct Preprocessor {
    /// Блок: номера условий его веток (в `conditions`) и ветка, в которой он
    /// стоит (`0` — вне блоков, иначе номер в `branches` с единицы).
    blocks: Vec<(Vec<usize>, usize)>,
    /// Ветка: `(блок, номер ветки в блоке)`.
    branches: Vec<(usize, usize)>,
    /// Для каждого символа `code`: ветка, в которой он стоит (`0` — вне блоков),
    /// `DELETED` — внутри `#Удаление`. Пусто, если строк препроцессора нет.
    place: Vec<usize>,
}

const DELETED: usize = usize::MAX;

impl Preprocessor {
    fn new(chars: &[char]) -> Self {
        let mut this = Preprocessor {
            blocks: Vec::new(),
            branches: Vec::new(),
            place: Vec::new(),
        };
        if !chars.iter().any(|c| matches!(*c, PP_OPEN | PP_DELETE)) {
            return this;
        }
        this.place.reserve(chars.len());
        // Открытые блоки: номер блока; текущая ветка — последняя у блока.
        let mut open: Vec<usize> = Vec::new();
        let mut current = 0usize;
        let mut deleted = 0usize;
        let mut condition = 0usize;
        for c in chars {
            match *c {
                PP_OPEN => {
                    this.blocks.push((vec![condition], current));
                    condition += 1;
                    open.push(this.blocks.len() - 1);
                    this.branches.push((this.blocks.len() - 1, 0));
                    current = this.branches.len();
                }
                PP_MID => {
                    condition += 1;
                    if let Some(&b) = open.last() {
                        this.blocks[b].0.push(condition - 1);
                        this.branches.push((b, this.blocks[b].0.len() - 1));
                        current = this.branches.len();
                    }
                }
                PP_CLOSE => {
                    if let Some(b) = open.pop() {
                        current = this.blocks[b].1;
                    }
                }
                PP_DELETE => deleted += 1,
                PP_END_DELETE => deleted = deleted.saturating_sub(1),
                _ => {}
            }
            this.place.push(if deleted > 0 { DELETED } else { current });
        }
        this
    }

    fn place(&self, position: usize) -> usize {
        self.place.get(position).copied().unwrap_or(0)
    }

    fn parent(&self, branch: usize) -> usize {
        self.blocks[self.branches[branch - 1].0].1
    }
}

/// Условие строки `#Если` / `#ИначеЕсли` (`#Иначе` — [`Condition::True`]):
/// символы препроцессора, `НЕ`, `И`, `ИЛИ` и скобки. Русские имена символов
/// приведены к английским.
#[derive(Debug, PartialEq)]
enum Condition {
    True,
    Symbol(String),
    Not(Box<Condition>),
    And(Box<Condition>, Box<Condition>),
    Or(Box<Condition>, Box<Condition>),
}

impl Condition {
    fn eval<'a>(
        &'a self,
        value: &impl Fn(ConditionSymbol<'a>) -> Result<bool, ConditionSymbol<'a>>,
    ) -> Result<bool, ConditionSymbol<'a>> {
        Ok(match self {
            Condition::True => true,
            Condition::Symbol(name) => value(ConditionSymbol::Named(name))?,
            Condition::Not(c) => !c.eval(value)?,
            Condition::And(a, b) => a.eval(value)? && b.eval(value)?,
            Condition::Or(a, b) => a.eval(value)? || b.eval(value)?,
        })
    }
}

/// Условие строки препроцессора `line` с `#Если`, `#ИначеЕсли` или `#Иначе`;
/// `None` — условие не разобрано.
fn preprocessor_condition(line: &str) -> Option<Condition> {
    let mut tokens: Vec<String> = Vec::new();
    let mut chars = line.trim_start().trim_start_matches('#').chars().peekable();
    while let Some(&c) = chars.peek() {
        if is_word(c) {
            let mut word = String::new();
            while let Some(&c) = chars.peek().filter(|c| is_word(**c)) {
                word.push(c);
                chars.next();
            }
            tokens.push(word.to_lowercase());
        } else if c == '(' || c == ')' {
            tokens.push(c.to_string());
            chars.next();
        } else if c.is_whitespace() {
            chars.next();
        } else {
            return None;
        }
    }
    let (keyword, rest) = tokens.split_first()?;
    if matches!(keyword.as_str(), "иначе" | "else") {
        return rest.is_empty().then_some(Condition::True);
    }
    let (then, expression) = rest.split_last()?;
    if !matches!(then.as_str(), "тогда" | "then") {
        return None;
    }
    let mut position = 0;
    let condition = parse_or(expression, &mut position)?;
    (position == expression.len()).then_some(condition)
}

fn parse_or(tokens: &[String], position: &mut usize) -> Option<Condition> {
    let mut left = parse_and(tokens, position)?;
    while tokens
        .get(*position)
        .is_some_and(|t| t == "или" || t == "or")
    {
        *position += 1;
        left = Condition::Or(Box::new(left), Box::new(parse_and(tokens, position)?));
    }
    Some(left)
}

fn parse_and(tokens: &[String], position: &mut usize) -> Option<Condition> {
    let mut left = parse_not(tokens, position)?;
    while tokens
        .get(*position)
        .is_some_and(|t| t == "и" || t == "and")
    {
        *position += 1;
        left = Condition::And(Box::new(left), Box::new(parse_not(tokens, position)?));
    }
    Some(left)
}

fn parse_not(tokens: &[String], position: &mut usize) -> Option<Condition> {
    let token = tokens.get(*position)?;
    *position += 1;
    match token.as_str() {
        "не" | "not" => Some(Condition::Not(Box::new(parse_not(tokens, position)?))),
        "(" => {
            let inner = parse_or(tokens, position)?;
            (tokens.get(*position)? == ")").then(|| {
                *position += 1;
                inner
            })
        }
        ")" | "и" | "and" | "или" | "or" => None,
        name => Some(Condition::Symbol(
            match name {
                "клиент" => "client",
                "сервер" => "server",
                "наклиенте" => "atclient",
                "насервере" => "atserver",
                "тонкийклиент" => "thinclient",
                "вебклиент" => "webclient",
                "внешнеесоединение" => "externalconnection",
                "толстыйклиентобычноеприложение" => {
                    "thickclientordinaryapplication"
                }
                "толстыйклиентуправляемоеприложение" => {
                    "thickclientmanagedapplication"
                }
                "мобильныйклиент" => "mobileclient",
                "мобильноеприложениеклиент" => "mobileappclient",
                "мобильноеприложениесервер" => "mobileappserver",
                "мобильныйавтономныйсервер" => "mobilestandaloneserver",
                other => other,
            }
            .to_string(),
        )),
    }
}

/// Строки препроцессора в коде модуля, который собирает
/// [`extract_code_usages`] для [`TypeArguments`]: `#Если`, следующая
/// ветка (`#ИначеЕсли`, `#Иначе`), `#КонецЕсли`, начало и конец `#Удаление`.
/// Ветки `#Если` — альтернативы; код `#Вставка` действует наравне с соседним,
/// поэтому его строки ничего не делят.
const PP_OPEN: char = '\u{1}';
const PP_MID: char = '\u{2}';
const PP_CLOSE: char = '\u{3}';
const PP_DELETE: char = '\u{4}';
const PP_END_DELETE: char = '\u{5}';

/// Символ вида для строки препроцессора `line` (код строки начинается с `#`);
/// `None` — строка не делит выражение (`#Вставка`, `#Область` и их концы).
fn preprocessor_mark(line: &str) -> Option<char> {
    let word: String = line
        .trim_start()
        .trim_start_matches('#')
        .trim_start()
        .chars()
        .take_while(|c| is_word(*c))
        .collect::<String>()
        .to_lowercase();
    match word.as_str() {
        "если" | "if" => Some(PP_OPEN),
        "иначеесли" | "elsif" | "иначе" | "else" => Some(PP_MID),
        "конецесли" | "endif" => Some(PP_CLOSE),
        "удаление" | "delete" => Some(PP_DELETE),
        "конецудаления" | "enddelete" => Some(PP_END_DELETE),
        _ => None,
    }
}

/// Разделитель частей вызова в коде модуля: пробел, перевод строки, строка
/// препроцессора.
fn is_gap(c: char) -> bool {
    c.is_whitespace() || matches!(c, PP_OPEN | PP_MID | PP_CLOSE | PP_DELETE | PP_END_DELETE)
}

pub(crate) fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Маркер строкового литерала в `code`-строке от `scan_line`: встаёт на место
/// кавычки-открытия. По нему `template_calls` связывает вызов с содержимым
/// литерала (сам литерал вырезан из `code`). Управляющий символ не бывает
/// частью реального BSL-кода, поэтому слова/пары `dotted_pairs` он не ломает.
pub(crate) const STRING_MARKER: char = '\u{0}';

/// Разделить строку кода на «реальный код» (без строк/комментариев) и список
/// фрагментов строковых литералов. Порт `_scan_module` (по одной строке).
/// `in_string` — открыт ли многострочный литерал с предыдущей строки.
/// Возвращает `(code, strings, in_string_after)`. Каждому литералу в `code`
/// отвечает маркер [`STRING_MARKER`] в порядке появления (нумерация маркеров
/// совпадает с нумерацией `strings`), — это позволяет искать `Вызов("литерал")`.
///
/// Комментарии внутри многострочного литерала в фрагменты не попадают (#142):
///   * строка модуля, начатая с `//`, закомментирована целиком: фрагмент пустой,
///     кавычки в ней литерал не закрывают;
///   * в строке, начатой с `|`, фрагмент кончается перед `//` вне константы
///     запроса (`""…""`). Для самого модуля это обычный текст литерала, поэтому
///     закрывающая кавычка ищется и после `//`.
pub(crate) fn scan_line(raw: &str, mut in_string: bool) -> (String, Vec<String>, bool) {
    let head = raw.trim_start();
    if in_string && head.starts_with("//") {
        return (STRING_MARKER.to_string(), vec![String::new()], true);
    }
    // Разбирается продолжение литерала, начатое с `|`.
    let mut continuation = in_string && head.starts_with('|');
    let mut in_query_constant = false;
    let mut query_comment: Option<usize> = None;
    // Все разделители — ASCII, поэтому разбор идёт по байтам, а код и литералы
    // берутся кусками исходной строки: посимвольная копия каждой строки модуля
    // занимала заметную часть первичной индексации.
    let bytes = raw.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut code = String::with_capacity(n + 1);
    let mut strings: Vec<String> = Vec::new();
    // Начало текущего куска: литерала (внутри строки) или кода (вне её).
    let mut start = 0usize;
    if in_string {
        // Продолжение многострочного литерала: маркер ставится на его месте и
        // в начале строки, чтобы порядок маркеров и `strings` совпадал.
        code.push(STRING_MARKER);
    }

    while i < n {
        let b = bytes[i];
        if in_string {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    in_query_constant = !in_query_constant;
                    i += 2; // экранированная "" — остаёмся в строке
                    continue;
                }
                let end = query_comment.take().unwrap_or(i);
                strings.push(raw[start..end].to_string());
                in_string = false;
                continuation = false;
                start = i + 1;
            } else if continuation
                && !in_query_constant
                && query_comment.is_none()
                && b == b'/'
                && bytes.get(i + 1) == Some(&b'/')
            {
                query_comment = Some(i);
            }
        } else if b == b'"' {
            code.push_str(&raw[start..i]);
            code.push(STRING_MARKER);
            in_string = true;
            start = i + 1;
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            break; // комментарий до конца строки — ни код, ни строка
        }
        i += 1;
    }
    if in_string {
        // Литерал продолжается на следующей строке — отдаём фрагмент этой строки.
        strings.push(raw[start..query_comment.unwrap_or(n)].to_string());
    } else {
        code.push_str(&raw[start..i]);
    }
    (code, strings, in_string)
}

/// Строка модуля после [`scan_line`].
struct ScannedLine {
    code: String,
    strings: Vec<String>,
    /// Строка началась внутри многострочного литерала.
    started_in_string: bool,
    /// Литерал не закрыт и продолжается на следующей строке.
    carry: bool,
}

/// Разобрать модуль построчно один раз: результат читают оба набора каналов.
fn scan_module(content: &str) -> Vec<ScannedLine> {
    let mut in_string = false;
    content
        .split('\n')
        .map(|raw| {
            let started_in_string = in_string;
            let (code, strings, carry) =
                scan_line(raw.strip_suffix('\r').unwrap_or(raw), in_string);
            in_string = carry;
            ScannedLine {
                code,
                strings,
                started_in_string,
                carry,
            }
        })
        .collect()
}

/// Совпадает ли слово с одним из имён без учёта регистра. Имена — в нижнем
/// регистре. Без выделения памяти: так проверяется каждое слово строки.
fn word_in(word: &[char], names: &[&str]) -> bool {
    names
        .iter()
        .any(|name| word.iter().flat_map(|c| c.to_lowercase()).eq(name.chars()))
}

fn is_space(c: char) -> bool {
    c == ' ' || c == '\t'
}

/// Имена макетов из вызовов `ПолучитьМакет("Имя")` / `ПолучитьОбщийМакет("Имя")`
/// (в английском варианте языка — `GetTemplate` / `GetCommonTemplate`, приёмники
/// `ThisObject` / `Object`) в РЕАЛЬНОМ коде строки (Требование 2 ТЗ C2):
///   * имя — ОДИН строковый литерал-аргумент: `ПолучитьМакет("X" + Y)`,
///     `ПолучитьМакет(Переменная)`, второй аргумент — цели не дают;
///   * ГОЛАЯ форма (без приёмника) и приёмник-сам-объект (`ЭтотОбъект`,
///     `Объект`) — `template_call`: при известном `owner_ref` ссылка сразу
///     разрешается (`<Владелец>.Template.<Имя>`), иначе остаётся парой
///     `object_ref = "Template"` + `member_path`;
///   * `ПолучитьОбщийМакет` — `common_template_call` с разрешённой ссылкой
///     `CommonTemplate.<Имя>`: имя общего макета уникально, владелец не нужен;
///   * МЕТОД-форма — `Справочники.X.ПолучитьМакет("Y")` (EN: `Catalogs.X`):
///     если первый идентификатор приёмника есть в [`manager_map`], владелец
///     известен сразу → `template_call_via_manager` с
///     `object_ref = "<canonical>.<ВторойИдент>"` (резолв по файлу не нужен);
///     иначе (`Переменная.ПолучитьМакет("Y")`,
///     `ПолучитьМакетОбъекта(Ссылка).ПолучитьМакет("Y")`) —
///     `template_call_via_receiver`: при известном `owner_ref` макет
///     приписывается владельцу модуля (допущение: в форме отчёта так берут макет
///     своего объекта), иначе остаётся парой-счётчиком;
///   * имя обязано быть похожим на идентификатор 1С (буквы/цифры/`_`).
///
/// Возвращает разобранные строки обращений.
fn template_calls(
    code: &str,
    strings: &[String],
    line: usize,
    owner_ref: Option<&str>,
) -> Vec<CodeUsage> {
    let chars: Vec<char> = code.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < n {
        if !is_word(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && is_word(chars[i]) {
            i += 1;
        }
        let word = &chars[start..i];
        let kind = if word_in(word, &["получитьмакет", "gettemplate"]) {
            "template_call"
        } else if word_in(word, &["получитьобщиймакет", "getcommontemplate"]) {
            "common_template_call"
        } else {
            continue;
        };
        let common = kind == "common_template_call";
        let method_form = start > 0 && chars[start - 1] == '.';
        // Владелец из менеджер-приёмника: `Справочники.X.ПолучитьМакет` →
        // `Catalog.X`; None — приёмник не менеджер коллекции (или формы нет).
        let manager_owner = if method_form {
            receiver_manager_owner(&chars, start - 1)
        } else {
            None
        };
        let mut j = i;
        while j < n && is_space(chars[j]) {
            j += 1;
        }
        if j >= n || chars[j] != '(' {
            continue;
        }
        j += 1;
        while j < n && is_space(chars[j]) {
            j += 1;
        }
        if j >= n || chars[j] != STRING_MARKER {
            push_non_literal_marker(
                &mut out,
                common,
                manager_owner.as_deref().or(owner_ref),
                line,
            );
            continue; // аргумент не литерал (выражение/переменная/перенос строки)
        }
        // Номер маркера = индекс литерала в `strings` этой строки.
        let ordinal = chars[..j].iter().filter(|c| **c == STRING_MARKER).count();
        j += 1;
        // Только закрывающая скобка сразу: иначе это склейка или 2-й аргумент.
        while j < n && is_space(chars[j]) {
            j += 1;
        }
        if j >= n || chars[j] != ')' {
            push_non_literal_marker(
                &mut out,
                common,
                manager_owner.as_deref().or(owner_ref),
                line,
            );
            continue;
        }
        i = j + 1;
        let name = match strings.get(ordinal) {
            Some(name) if !name.is_empty() && name.chars().all(is_word) => name.clone(),
            _ => {
                push_non_literal_marker(
                    &mut out,
                    common,
                    manager_owner.as_deref().or(owner_ref),
                    line,
                );
                continue;
            }
        };
        // Приёмник, указывающий на сам объект модуля: владелец макета — владелец
        // модуля (`owner_ref`), как и у галой формы.
        let self_receiver = method_form && {
            let chain = receiver_chain(&chars, start - 1);
            chain.len() == 1
                && matches!(
                    chain[0].to_lowercase().as_str(),
                    "этотобъект" | "объект" | "thisobject" | "object"
                )
        };
        let (object_ref, object_ref_key, usage_kind) = if let Some(owner) = manager_owner {
            let key = owner.to_lowercase();
            (owner, key, "template_call_via_manager")
        } else if common {
            // Общий макет: имя уникально в конфигурации — владелец не нужен.
            let resolved = format!("CommonTemplate.{name}");
            let key = resolved.to_lowercase();
            (resolved, key, kind)
        } else if !method_form || self_receiver {
            match owner_ref {
                Some(owner) => {
                    let resolved = format!("{owner}.Template.{name}");
                    let key = resolved.to_lowercase();
                    (resolved, key, kind)
                }
                None => ("Template".to_string(), "template".to_string(), kind),
            }
        } else {
            // Приёмник-выражение или нераспознанный идентификатор: из приёмника
            // владельца не вывести. При известном `owner_ref` макет приписывается
            // владельцу модуля — допущение прежнего канала (в форме отчёта так
            // берут макет СВОЕГО объекта); вид остаётся `template_call_via_receiver`,
            // чтобы число таких мест было видно счётчиком. Без `owner_ref` строка
            // остаётся парой без владельца.
            match owner_ref {
                Some(owner) => {
                    let resolved = format!("{owner}.Template.{name}");
                    let key = resolved.to_lowercase();
                    (resolved, key, "template_call_via_receiver")
                }
                None => (
                    "Template".to_string(),
                    "template".to_string(),
                    "template_call_via_receiver",
                ),
            }
        };
        out.push(CodeUsage {
            object_ref,
            object_ref_key,
            member_path: Some(name),
            usage_kind,
            line,
        });
    }
    out
}

/// Строка-маркер НЕРАСПОЗНАННОГО вызова макета: `ПолучитьМакет(Выражение)`,
/// склейка, второй аргумент или литерал не-идентификатор. Цель вызова
/// неизвестна, но владелец известен (менеджер-приёмник либо путь модуля) —
/// этого достаточно, чтобы в отчёте об объектах без ссылок вынести ЕГО макеты в
/// отдельную корзину вычисляемых ссылок, а не объявлять мёртвыми: имя собирается в
/// рантайме (движок регламентированных отчётов), и приговора тут быть не может.
///
/// Общий макет маркера не даёт: корзина вычисляемых ссылок — про макеты
/// владельца, а у общих макетов владельца нет. Вызов без владельца (общий
/// модуль) маркера тоже не даёт — приписать его некому.
fn push_non_literal_marker(
    out: &mut Vec<CodeUsage>,
    common: bool,
    owner: Option<&str>,
    line: usize,
) {
    if common {
        return;
    }
    let Some(owner) = owner else { return };
    out.push(CodeUsage {
        object_ref: owner.to_string(),
        object_ref_key: owner.to_lowercase(),
        member_path: None,
        usage_kind: "template_call_non_literal",
        line,
    });
}

/// Имя общего модуля из строкового доступа `ОбщийМодуль("Имя")` (EN-форма —
/// `CommonModule("Имя")`) в РЕАЛЬНОМ коде строки (Требование 2 ТЗ, C2).
/// Платформенная функция возвращает объект общего модуля ПО ИМЕНИ, поэтому
/// строковый литерал — ссылка на объект `CommonModule.<Имя>`; в
/// `proc_call_graph` такой ссылки нет (там только вызовы `Модуль.Метод()`), а в
/// `metadata_code_usages` до этого вида не было вовсе.
///
///   * имя — ОДИН строковый литерал и ЕДИНСТВЕННЫЙ аргумент: `ОбщийМодуль(Имя)`,
///     `ОбщийМодуль("X" + Суффикс)`, `ОбщийМодуль("X", Второй)` цели не дают
///     (форма названа в `channels_not_applied` как
///     `common_module_via_qualified_or_expression`);
///   * слева может стоять модуль — `ОбщегоНазначения.ОбщийМодуль("Имя")`: так
///     функцию БСП вызывают почти всегда (#149). Приёмник не проверяется: в УТ
///     все 8291 вызов с точкой берёт модуль или менеджер, в том числе через
///     переменную, где лежит `ОбщегоНазначения`;
///   * имя обязано быть похожим на идентификатор 1С (буквы/цифры/`_`);
///   * `"РегистрыСведений.Цены"` — менеджер объекта: `full_name_via_literal`, как
///     у имени в единственном числе (его находит [`standalone_full_name_usage`]).
///
/// EN-форма (`CommonModule("Имя")`) принята симметрично остальным формам этого
/// модуля; в проверенных выгрузках (prod3, ЗУП) она не встречалась — там только
/// RU-форма (проверено сплошным сканом всех `.bsl`).
///   * аргумент и закрывающая скобка могут стоять на следующих строках (#192):
///     незаконченный вызов хранится в `open`, номер строки — у литерала.
fn common_module_literals(
    code: &str,
    strings: &[String],
    line: usize,
    open: &mut Option<OpenModuleCall>,
) -> Vec<CodeUsage> {
    let chars: Vec<char> = code.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    // Продолжение вызова с прошлых строк. Пустая строка и комментарий его не рвут.
    if let Some(call) = open.take() {
        let head = code.trim_start_matches(is_gap);
        let (usage, tail) = match call {
            _ if head.is_empty() => {
                *open = Some(call);
                return out;
            }
            OpenModuleCall::Argument => match head.strip_prefix(STRING_MARKER) {
                Some(tail) => (
                    strings.first().and_then(|s| common_module_usage(s, line)),
                    tail.trim_start_matches(is_gap),
                ),
                None => (None, ""),
            },
            OpenModuleCall::Closing(usage) => (Some(usage), head),
        };
        if let Some(usage) = usage {
            if tail.is_empty() {
                *open = Some(OpenModuleCall::Closing(usage));
                return out;
            }
            out.extend(tail.starts_with(')').then_some(usage));
        }
    }
    while i < n {
        if !is_word(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && is_word(chars[i]) {
            i += 1;
        }
        if !word_in(&chars[start..i], &["общиймодуль", "commonmodule"]) {
            continue;
        }
        let mut j = i;
        while j < n && is_space(chars[j]) {
            j += 1;
        }
        if j >= n || chars[j] != '(' {
            continue;
        }
        j += 1;
        while j < n && is_space(chars[j]) {
            j += 1;
        }
        if chars[j..].iter().all(|c| is_gap(*c)) {
            *open = Some(OpenModuleCall::Argument);
            break;
        }
        if chars[j] != STRING_MARKER {
            continue; // аргумент не литерал (выражение/переменная)
        }
        // Номер маркера = индекс литерала в `strings` этой строки.
        let ordinal = chars[..j].iter().filter(|c| **c == STRING_MARKER).count();
        j += 1;
        // Только закрывающая скобка сразу: иначе это склейка или 2-й аргумент.
        while j < n && is_space(chars[j]) {
            j += 1;
        }
        let usage = strings
            .get(ordinal)
            .and_then(|literal| common_module_usage(literal, line));
        if chars[j..].iter().all(|c| is_gap(*c)) {
            *open = usage.map(OpenModuleCall::Closing);
            break;
        }
        if chars[j] != ')' {
            continue;
        }
        i = j + 1;
        out.extend(usage);
    }
    out
}

/// Вызов `ОбщийМодуль(`, который не кончился на своей строке.
enum OpenModuleCall {
    /// Ждём аргумент.
    Argument,
    /// Аргумент прочитан, ждём закрывающую скобку.
    Closing(CodeUsage),
}

/// Обращение по аргументу `ОбщийМодуль("…")`; `None` — это не имя.
fn common_module_usage(literal: &str, line: usize) -> Option<CodeUsage> {
    let (kind, name, usage_kind) = match literal.split_once('.') {
        None => ("CommonModule", literal, "common_module_via_literal"),
        Some((manager, name)) => (
            *manager_map().get(&manager.to_lowercase())?,
            name,
            "full_name_via_literal",
        ),
    };
    let is_name = !name.is_empty() && name.chars().all(is_word);
    is_name.then(|| make_usage(kind, name, None, usage_kind, line))
}

/// Владелец макета из менеджер-приёмника метод-вызова: `dot` указывает на `.`
/// перед именем метода; цепочка слева — `Идент(.Идент)*`. Если первый
/// идентификатор цепочки — менеджер коллекции из [`manager_map`] (не менее двух
/// сегментов), владелец известен: `<canonical>.<ВторойИдент>` (например
/// `Справочники.Вакансии` → `Catalog.Вакансии`). Иначе `None` — приёмник не
/// менеджер (переменная/объект), владельца по нему не вывести.
fn receiver_manager_owner(chars: &[char], dot: usize) -> Option<String> {
    let chain = receiver_chain(chars, dot);
    if chain.len() < 2 {
        return None;
    }
    let canon = manager_map().get(&chain[0].to_lowercase())?;
    Some(format!("{}.{}", canon, chain[1]))
}

/// Идентификаторы цепочки `Идент(.Идент)*`, стоящей непосредственно перед
/// точкой на позиции `dot` (`chars[dot] == '.'`), слева направо. Пустой вектор —
/// перед точкой идентификатора нет.
fn receiver_chain(chars: &[char], dot: usize) -> Vec<String> {
    let mut segs: Vec<String> = Vec::new();
    let mut k = dot;
    loop {
        if k == 0 {
            segs.clear();
            break;
        }
        let end = k; // эксклюзивная граница сегмента
        let mut s = end;
        while s > 0 && is_word(chars[s - 1]) {
            s -= 1;
        }
        if s == end {
            break; // нет идентификатора слева от точки — цепочка кончилась
        }
        segs.push(chars[s..end].iter().collect());
        if s > 0 && chars[s - 1] == '.' {
            k = s - 1;
        } else {
            break;
        }
    }
    segs.reverse();
    segs
}

/// Непересекающиеся пары `ident.ident` (аналог regex `(\w+)\.(\w+)` finditer).
/// Третий элемент пары — признак «это НЕ ссылка на объект метаданных» (E4):
/// метод (сразу за вторым идентификатором стоит `(`) или доступ к полю объекта
/// (первый идентификатор предшествуется `.`/словом). Признак применяют только к
/// глобальным «библиотекам» (`БиблиотекаКартинок.X`, `ЦветаСтиля.X`): там
/// `БиблиотекаКартинок.Есть(...)` — метод коллекции, а
/// `Объект.БиблиотекаКартинок.Комментарий` — поле объекта, а не объект-картинка.
///
/// Пары перекрываются: в `Метаданные.Справочники.X` коллекция стоит вторым
/// сегментом, и `Справочники.X` обязана попасть в выдачу (E-11). Поэтому пара —
/// это каждая точка, у которой с обеих сторон слова.
fn dotted_pairs(s: &str) -> Vec<(&str, &str, bool)> {
    let mut out = Vec::new();
    for (dot, _) in s.match_indices('.') {
        // Пробелы вокруг точки язык допускает: `Перечисления. ВидыОпераций`.
        let left = s[..dot].trim_end_matches(is_gap);
        let before = left.trim_end_matches(is_word);
        let right = s[dot + 1..].trim_start_matches(is_gap);
        let after = right.trim_start_matches(is_word);
        let (id1, id2) = (&left[before.len()..], &right[..right.len() - after.len()]);
        if id1.is_empty() || id2.is_empty() {
            continue;
        }
        // Доступ к полю: перед первым идентификатором стоит `.`; метод: сразу за
        // вторым идентификатором — открывающая скобка.
        let field = before.trim_end_matches(is_gap).ends_with('.');
        let method = after.trim_start_matches(is_gap).starts_with('(');
        out.push((id1, id2, field || method));
    }
    out
}

#[test]
fn dotted_pairs_allow_spaces_around_the_dot() {
    assert_eq!(
        dotted_pairs("А = Перечисления. Виды .Покупка; Б.Метод (1); В . Г"),
        [
            ("Перечисления", "Виды", false),
            ("Виды", "Покупка", true),
            ("Б", "Метод", true),
            ("В", "Г", false),
        ]
    );
    let mut tail = DottedTail::default();
    assert!(tail.manager_across("А = Справочники .", 1).is_empty());
    let found = tail.manager_across("Склады.Найти()", 2);
    assert_eq!(found, [("Catalog", "Склады".to_string(), 1)]);
}

/// Имена через точку в конце строки кода: продолжение бывает на следующей.
#[derive(Default)]
struct DottedTail {
    text: String,
    /// Строка, на которой стоит первое имя.
    line: usize,
}

impl DottedTail {
    /// Менеджеры, у которых коллекция и имя объекта стоят на разных строках.
    /// Строки обращений — строка коллекции, как у обращения в одну строку.
    fn manager_across(&mut self, code: &str, line: usize) -> Vec<(&'static str, String, usize)> {
        let part = |c: char| is_word(c) || c == '.' || is_gap(c);
        let code = code.trim_matches(is_gap);
        // Пустая строка и комментарий выражение не прерывают.
        if code.is_empty() {
            return Vec::new();
        }
        let head = &code[..code.len() - code.trim_start_matches(part).len()];
        let mut found = Vec::new();
        let continues =
            !self.text.is_empty() && (self.text.ends_with('.') != head.starts_with('.'));
        if continues {
            // Последнее имя прошлой строки и первое имя этой.
            let last = self.text.trim_end_matches('.').rsplit('.').next();
            let first = head.trim_start_matches(['.', ' ', '\t']);
            let first = &first[..first.len() - first.trim_start_matches(is_word).len()];
            let canon = last.and_then(|w| manager_map().get(&w.to_lowercase()));
            if let Some(&canon) = canon.filter(|_| !first.is_empty()) {
                found.push((canon, first.to_string(), self.line));
            }
        }
        let (body, dot) = match code.strip_suffix('.') {
            Some(body) => (body.trim_end_matches(is_gap), "."),
            None => (code, ""),
        };
        let tail = &body[body.trim_end_matches(|c| is_word(c) || c == '.').len()..];
        *self = DottedTail {
            text: format!("{tail}{dot}"),
            line,
        };
        found
    }
}

/// Обращения к менеджеру по имени в скобках: `Документы["Накладная"]` (#167).
/// Возвращает пары «канонический префикс, имя объекта».
///
///   * в скобках ОДИН строковый литерал, похожий на идентификатор 1С:
///     `Документы[Имя]` и `Документы["Имя" + Суффикс]` цели не дают;
///   * коллекция не стоит полем другого объекта (`Форма.Документы["Накладная"]`),
///     кроме `Метаданные.Документы["Накладная"]`.
fn bracketed_managers<'a>(code: &str, strings: &'a [String]) -> Vec<(&'static str, &'a str)> {
    let chars: Vec<char> = code.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    for open in (0..n).filter(|&i| chars[i] == '[') {
        let mut end = open;
        while end > 0 && is_space(chars[end - 1]) {
            end -= 1;
        }
        let mut start = end;
        while start > 0 && is_word(chars[start - 1]) {
            start -= 1;
        }
        let before: String = chars[..start].iter().collect();
        if let Some(owner) = before.trim_end_matches(is_space).strip_suffix('.') {
            let owner = owner.trim_end_matches(is_space).to_lowercase();
            let field = owner.trim_end_matches(is_word);
            let word = &owner[field.len()..];
            if field.ends_with('.') || !matches!(word, "метаданные" | "metadata") {
                continue;
            }
        }
        let collection: String = chars[start..end].iter().collect();
        let Some(&canon) = manager_map().get(&collection.to_lowercase()) else {
            continue;
        };
        let mut j = open + 1;
        while j < n && is_space(chars[j]) {
            j += 1;
        }
        if j >= n || chars[j] != STRING_MARKER {
            continue;
        }
        // Номер маркера = индекс литерала в `strings` этой строки.
        let ordinal = chars[..j].iter().filter(|c| **c == STRING_MARKER).count();
        j += 1;
        while j < n && is_space(chars[j]) {
            j += 1;
        }
        if j >= n || chars[j] != ']' {
            continue;
        }
        let Some(name) = strings.get(ordinal) else {
            continue;
        };
        let starts_as_name = name.starts_with(|c: char| c.is_alphabetic() || c == '_');
        if starts_as_name && name.chars().all(is_word) {
            out.push((canon, name.as_str()));
        }
    }
    out
}

/// Непересекающиеся пути `ident.ident(.ident)?` (аналог regex
/// `(\w+)\.(\w+)(?:\.(\w+))?` finditer; 3-й сегмент опционален и жадный).
fn path_triples(s: &str) -> Vec<(String, String, Option<String>)> {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < n {
        if is_word(chars[i]) {
            let st = i;
            while i < n && is_word(chars[i]) {
                i += 1;
            }
            if i + 1 < n && chars[i] == '.' && is_word(chars[i + 1]) {
                let id1: String = chars[st..i].iter().collect();
                i += 1;
                let s2 = i;
                while i < n && is_word(chars[i]) {
                    i += 1;
                }
                let id2: String = chars[s2..i].iter().collect();
                // опциональный 3-й сегмент
                let mut id3: Option<String> = None;
                if i + 1 < n && chars[i] == '.' && is_word(chars[i + 1]) {
                    i += 1;
                    let s3 = i;
                    while i < n && is_word(chars[i]) {
                        i += 1;
                    }
                    id3 = Some(chars[s3..i].iter().collect());
                }
                out.push((id1, id2, id3));
            }
        } else {
            i += 1;
        }
    }
    out
}

fn make_usage(
    canonical: &str,
    name: &str,
    member: Option<String>,
    kind: &'static str,
    line: usize,
) -> CodeUsage {
    let object_ref = format!("{}.{}", canonical, name);
    let object_ref_key = object_ref.to_lowercase();
    CodeUsage {
        object_ref,
        object_ref_key,
        member_path: member,
        usage_kind: kind,
        line,
    }
}

/// Виртуальные таблицы языка запросов 1С: третий сегмент пути метаданных вида
/// `<Тип>.<Имя>.<ВиртуальнаяТаблица>` — это НЕ табличная часть объекта, а
/// виртуальная таблица платформы (остатки регистра, срез последних и т.п.).
/// Такое обращение остаётся обращением к самому объекту, поэтому третий сегмент
/// в `member_path` не пишется.
pub const QUERY_VIRTUAL_TABLES: &[&str] = &[
    // Русские имена.
    "Остатки",
    "Обороты",
    "ОстаткиИОбороты",
    "СрезПоследних",
    "СрезПервых",
    "ДвиженияСубконто",
    "ДвиженияССубконто",
    "ОборотыДтКт",
    "Изменения",
    // Английские соответствия (тексты запросов встречаются на обоих языках).
    "Balance",
    "Turnovers",
    "BalanceAndTurnovers",
    "SliceLast",
    "SliceFirst",
    "RecordsWithExtDimensions",
    "DrCrTurnovers",
    "Changes",
];

/// Литералы — прямые первые аргументы вызовов, которые принимают полное имя
/// формы (`ОткрытьФорму`, `ПолучитьФорму`, `OpenForm`, `GetForm`),
/// предопределённого значения (`ПредопределенноеЗначение`, `PredefinedValue`)
/// или пространства блокировки (`<Блокировка>.Добавить`/`.Add` на переменной,
/// созданной `Новый БлокировкаДанных`/`New DataLock` в той же процедуре):
/// номер литерала в строке и вид обращения (#121, #129).
///
/// Такой литерал — не текст запроса. Формы и предопределённые значения
/// берутся только голой формой вызова (метод чужого объекта может значить
/// другое), литерал должен стоять первым аргументом, а за ним сразу идти `,`,
/// `)` или конец строки. Вторым значением возвращается вид вызова, у которого
/// открывающая скобка закрывает строку: его аргумент — на следующей строке.
fn literal_call_args(
    code: &str,
    lock_vars: &HashSet<String>,
) -> (Vec<(usize, &'static str)>, Option<&'static str>) {
    let chars: Vec<char> = code.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut trailing = None;
    let mut i = 0usize;
    while i < n {
        if !is_word(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && is_word(chars[i]) {
            i += 1;
        }
        let word = &chars[start..i];
        let after_dot = start > 0 && chars[start - 1] == '.';
        let kind = if after_dot {
            if !word_in(word, &["добавить", "add"])
                || !receiver_is_lock(&chars, start - 1, lock_vars)
            {
                continue;
            }
            "data_lock_via_literal"
        } else if word_in(
            word,
            &["открытьформу", "получитьформу", "openform", "getform"],
        ) {
            "form_via_literal"
        } else if word_in(word, &["предопределенноезначение", "predefinedvalue"])
        {
            "predefined_via_literal"
        } else {
            continue;
        };
        let mut j = i;
        while j < n && is_space(chars[j]) {
            j += 1;
        }
        if j >= n || chars[j] != '(' {
            continue;
        }
        j += 1;
        while j < n && is_space(chars[j]) {
            j += 1;
        }
        if j >= n {
            trailing = Some(kind);
            continue;
        }
        if chars[j] != STRING_MARKER {
            continue;
        }
        let ordinal = chars[..j].iter().filter(|c| **c == STRING_MARKER).count();
        j += 1;
        while j < n && is_space(chars[j]) {
            j += 1;
        }
        if j >= n || chars[j] == ',' || chars[j] == ')' {
            out.push((ordinal, kind));
        }
    }
    (out, trailing)
}

/// Приёмник `<Имя>.` перед точкой на позиции `dot` — переменная блокировки.
fn receiver_is_lock(chars: &[char], dot: usize, lock_vars: &HashSet<String>) -> bool {
    if lock_vars.is_empty() {
        return false;
    }
    let mut s = dot;
    while s > 0 && is_word(chars[s - 1]) {
        s -= 1;
    }
    // Цепочка `А.Б.Добавить` — приёмник не голая переменная.
    if s == dot || (s > 0 && chars[s - 1] == '.') {
        return false;
    }
    let name: String = chars[s..dot].iter().collect();
    lock_vars.contains(&name.to_lowercase())
}

/// Присваивания строки: `<Имя> = <выражение>`. Переменная, получившая
/// `Новый БлокировкаДанных`/`New DataLock`, попадает в набор; получившая
/// другое значение — уходит из него.
fn track_lock_assignments(code: &str, lock_vars: &mut HashSet<String>) {
    if !code.contains('=') {
        return;
    }
    let chars: Vec<char> = code.chars().collect();
    let n = chars.len();
    for (eq, &c) in chars.iter().enumerate() {
        if c != '=' {
            continue;
        }
        // `<>`, `<=`, `>=` и сравнение `= =` не присваивание.
        if eq > 0 && matches!(chars[eq - 1], '<' | '>') {
            continue;
        }
        let mut e = eq;
        while e > 0 && is_space(chars[e - 1]) {
            e -= 1;
        }
        let mut s = e;
        while s > 0 && is_word(chars[s - 1]) {
            s -= 1;
        }
        if s == e {
            continue;
        }
        // Слева от имени — только начало оператора: начало строки, `;` или пробелы.
        let mut b = s;
        while b > 0 && is_space(chars[b - 1]) {
            b -= 1;
        }
        if b > 0 && chars[b - 1] != ';' {
            continue;
        }
        let mut words = chars[eq + 1..n]
            .split(|c| !is_word(*c))
            .filter(|w| !w.is_empty());
        let is_lock = words.next().is_some_and(|w| word_in(w, &["новый", "new"]))
            && words
                .next()
                .is_some_and(|w| word_in(w, &["блокировкаданных", "datalock"]));
        if !is_lock && lock_vars.is_empty() {
            continue;
        }
        let name = chars[s..e].iter().collect::<String>().to_lowercase();
        if is_lock {
            lock_vars.insert(name);
        } else {
            lock_vars.remove(&name);
        }
    }
}

/// Начало или конец процедуры/функции: граница области переменных блокировки.
fn is_method_boundary(code: &str) -> bool {
    let code = code.trim_start();
    // Первые буквы искомых слов: остальные строки незачем приводить к нижнему
    // регистру целиком.
    if !code.starts_with([
        'а', 'А', 'a', 'A', 'п', 'П', 'p', 'P', 'ф', 'Ф', 'f', 'F', 'к', 'К', 'e', 'E',
    ]) {
        return false;
    }
    let low = code.to_lowercase();
    let low = low
        .strip_prefix("асинх ")
        .or_else(|| low.strip_prefix("async "))
        .unwrap_or(&low)
        .trim_start();
    [
        "процедура ",
        "функция ",
        "procedure ",
        "function ",
        "конецпроцедуры",
        "конецфункции",
        "endprocedure",
        "endfunction",
    ]
    .iter()
    .any(|kw| low.starts_with(kw))
}

/// Склеен ли литерал с номером `ordinal` в строке кода с соседним выражением
/// через `+`: тогда это кусок собираемого текста (запроса), а не отдельное имя.
fn literal_concatenated(code: &str, ordinal: usize) -> bool {
    let chars: Vec<char> = code.chars().collect();
    let Some(pos) = chars
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == STRING_MARKER)
        .nth(ordinal)
        .map(|(i, _)| i)
    else {
        return false;
    };
    let mut l = pos;
    while l > 0 && is_space(chars[l - 1]) {
        l -= 1;
    }
    let mut r = pos + 1;
    while r < chars.len() && is_space(chars[r]) {
        r += 1;
    }
    (l > 0 && chars[l - 1] == '+') || (r < chars.len() && chars[r] == '+')
}

/// Имена стандартных форм объектов (третий сегмент полного имени формы).
const STANDARD_FORM_NAMES: &[&str] = &[
    "формаобъекта",
    "формасписка",
    "формавыбора",
    "формагруппы",
    "формавыборагруппы",
    "формазаписи",
    "формаотчета",
    "формавыборагруппыисписка",
    "формаварианта",
    "форманастроек",
    "objectform",
    "listform",
    "choiceform",
    "folderform",
    "folderchoiceform",
    "recordform",
    "reportform",
    "variantform",
    "settingsform",
];

/// Отдельный литерал — ровно полное имя объекта метаданных
/// `<Тип>.<Объект>[.<Член>…]` (строка целиком, без текста вокруг):
///   * форма (`<Тип>.<Объект>.Форма.<Имя>` или стандартная форма
///     `<Тип>.<Объект>.ФормаСписка`) — `form_via_literal`;
///   * всё прочее — `full_name_via_literal` с третьим сегментом в
///     `member_path`, как у `query`.
///
/// `None` — литерал не полное имя (текст запроса, склейка, чужой тип).
fn standalone_full_name_usage(literal: &str, line: usize) -> Option<CodeUsage> {
    let parts: Vec<&str> = literal.trim().split('.').collect();
    if parts.len() < 2
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(is_word))
    {
        return None;
    }
    let canon = *query_map().get(&parts[0].to_lowercase())?;
    let form_member = match parts.as_slice() {
        [_, _, form] if STANDARD_FORM_NAMES.contains(&form.to_lowercase().as_str()) => {
            Some(form.to_string())
        }
        [_, _, seg, form] if matches!(seg.to_lowercase().as_str(), "форма" | "form") => {
            Some(format!("Form.{form}"))
        }
        _ => None,
    };
    Some(match form_member {
        Some(member) => make_usage(canon, parts[1], Some(member), "form_via_literal", line),
        None => make_usage(
            canon,
            parts[1],
            parts.get(2).map(|s| s.to_string()),
            "full_name_via_literal",
            line,
        ),
    })
}

/// Литерал называет объект, но текстом запроса быть не может (#192): навигационная
/// ссылка `e1cib/list/Справочник.Товары` или имя типа с пространством имён
/// `{http://…}Справочник.Товары`. Начало имени, склеенное с переменной
/// (`"Справочник.Товары." + Имя`), остаётся `query`: так собирают и таблицу запроса.
fn names_object_outside_query(literal: &str) -> bool {
    let text = literal.trim();
    let link = text
        .get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case("e1cib/"));
    let typed = text.starts_with('{')
        && text.split_once('}').is_some_and(|(_, name)| {
            name.split('.')
                .all(|part| !part.is_empty() && part.chars().all(is_word))
        });
    link || typed
}

/// Пространство блокировки `<Тип>.<Объект>[.<Член>]` из аргумента
/// `<Блокировка>.Добавить("…")`.
fn data_lock_usage(literal: &str, line: usize) -> Option<CodeUsage> {
    let parts: Vec<&str> = literal.trim().split('.').collect();
    if parts.len() < 2
        || parts.len() > 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(is_word))
    {
        return None;
    }
    let canon = *query_map().get(&parts[0].to_lowercase())?;
    Some(make_usage(
        canon,
        parts[1],
        parts.get(2).map(|s| s.to_string()),
        "data_lock_via_literal",
        line,
    ))
}

/// Обращение по полному имени из литерала [`literal_call_args`].
///
///   * `form_via_literal`: `<Тип>.<Объект>.Форма.<Имя>` → `member_path =
///     "Form.<Имя>"`; стандартная форма `<Тип>.<Объект>.<ИмяФормы>` →
///     `member_path = "<ИмяФормы>"`; `<Тип>.<Объект>` → без `member_path`;
///   * `predefined_via_literal`: `<Тип>.<Объект>.<Значение>` →
///     `member_path = "<Значение>"`.
///
/// `object_ref` — канонический объект-владелец. Неразобранная строка (`None`)
/// остаётся прежнему разбору литерала.
fn literal_call_usage(kind: &'static str, literal: &str, line: usize) -> Option<CodeUsage> {
    let parts: Vec<&str> = literal.trim().split('.').collect();
    if parts.len() < 2
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(is_word))
    {
        return None;
    }
    let canon = *query_map().get(&parts[0].to_lowercase())?;
    let member = match (kind, parts.as_slice()) {
        ("form_via_literal", [_, _]) => None,
        ("form_via_literal", [_, _, form]) => Some(form.to_string()),
        ("form_via_literal", [_, _, seg, form])
            if matches!(seg.to_lowercase().as_str(), "форма" | "form") =>
        {
            Some(format!("Form.{form}"))
        }
        ("predefined_via_literal", [_, _, value]) => Some(value.to_string()),
        _ => return None,
    };
    Some(make_usage(canon, parts[1], member, kind, line))
}

/// Извлечь обращения к объектам метаданных из тела `.bsl`-модуля.
///
/// Базовые каналы: `manager` (пары «коллекция.объект» и имя в скобках
/// `Коллекция["Объект"]` в коде), `ref_type` и
/// `query` (пути метаданных в строковых литералах). Каналы по строковым
/// аргументам (`ПолучитьМакет`/`ОбщийМодуль`, «библиотеки» картинок и стиля)
/// живут в [`extract_extra_usages`]; индексатор складывает оба набора через
/// [`extract_code_usages_for_index`].
pub fn extract_code_usages(content: &str) -> Vec<CodeUsage> {
    code_usages(&scan_module(content))
}

fn code_usages(lines: &[ScannedLine]) -> Vec<CodeUsage> {
    let mut out: Vec<CodeUsage> = Vec::new();
    // Литералов на предыдущих строках: номер литерала в модуле.
    let mut literals_before = 0usize;
    // Строки `out` с полем через точку, имя которого может оказаться псевдонимом,
    // объявленным ниже по модулю, и номер литерала: решаются после прохода.
    let mut pending: Vec<(usize, String, usize)> = Vec::new();
    // Вызов, аргумент которого перенесён на следующую строку (#129).
    let mut pending_call: Option<&'static str> = None;
    // Переменные `Новый БлокировкаДанных` текущей процедуры (#129).
    let mut lock_vars: HashSet<String> = HashSet::new();
    // Имена через точку, которыми кончилась прошлая строка кода.
    let mut chain = DottedTail::default();
    // Строка кода кончилась `+`: первый литерал следующей — продолжение склейки.
    let mut prev_ends_plus = false;

    for (idx, scanned) in lines.iter().enumerate() {
        let lineno = idx + 1;
        let (code, strings) = (&scanned.code, &scanned.strings);
        let (started_in_string, carry) = (scanned.started_in_string, scanned.carry);
        if !started_in_string && is_method_boundary(code) {
            lock_vars.clear();
            pending_call = None;
        }

        // Имя перенесено на другую строку: `Справочники.⏎Склады` или `Справочники⏎.Склады`.
        if !started_in_string {
            for (canon, name, line) in chain.manager_across(code, lineno) {
                out.push(make_usage(canon, &name, None, "manager", line));
            }
        }

        // manager — только в реальном коде (строки/комментарии вырезаны).
        if code.contains('.') {
            for (g1, g2, _) in dotted_pairs(code) {
                if let Some(&canon) = manager_map().get(&g1.to_lowercase()) {
                    out.push(make_usage(canon, g2, None, "manager", lineno));
                }
            }
        }
        if code.contains('[') {
            for (canon, name) in bracketed_managers(code, strings) {
                out.push(make_usage(canon, name, None, "manager", lineno));
            }
        }

        // ref_type / query — только внутри строковых литералов.
        let literal_base = literals_before;
        literals_before += strings.len();
        track_lock_assignments(code, &mut lock_vars);
        let (mut call_args, trailing) = if code.contains('(') {
            literal_call_args(code, &lock_vars)
        } else {
            (Vec::new(), None)
        };
        // Аргумент вызова с прошлой строки: первый литерал строки, за которым
        // сразу `,`, `)` или конец строки.
        if let Some(kind) = pending_call.take() {
            let head = code.trim_start_matches(is_gap);
            if head.is_empty() {
                pending_call = Some(kind);
            } else if !started_in_string && head.starts_with(STRING_MARKER) {
                let tail = head[STRING_MARKER.len_utf8()..].trim_start_matches(is_space);
                if tail.is_empty() || tail.starts_with(',') || tail.starts_with(')') {
                    call_args.push((0, kind));
                }
            }
        }
        if trailing.is_some() {
            pending_call = trailing;
        }
        let last = strings.len().saturating_sub(1);
        for (k, content) in strings.iter().enumerate() {
            if !content.contains('.') {
                continue;
            }
            // Полное имя формы, предопределённого значения или пространства
            // блокировки в аргументе вызова — своя категория, а не `query`
            // (#121, #129). Неразобранный литерал остаётся прежнему разбору.
            if let Some(usage) = call_args
                .iter()
                .find(|(ordinal, _)| *ordinal == k)
                .and_then(|&(_, kind)| match kind {
                    "data_lock_via_literal" => data_lock_usage(content, lineno),
                    _ => literal_call_usage(kind, content, lineno),
                })
            {
                out.push(usage);
                continue;
            }
            // Отдельный литерал целиком из полного имени — не текст запроса
            // (#129). Куски многострочного литерала и склейки через `+` —
            // части собираемого текста, их разбирает прежний путь.
            let complete = !(k == 0 && started_in_string || k == last && carry);
            let glued_from_above = k == 0
                && prev_ends_plus
                && code.trim_start_matches(is_gap).starts_with(STRING_MARKER);
            if complete && !glued_from_above && !literal_concatenated(code, k) {
                if let Some(usage) = standalone_full_name_usage(content, lineno) {
                    out.push(usage);
                    continue;
                }
            }
            let named = !(k == 0 && started_in_string) && names_object_outside_query(content);
            for (g1, g2, g3) in path_triples(content) {
                let low = g1.to_lowercase();
                // У типа табличной части за объектом всегда идёт имя табличной
                // части, хотя бы шаблоном (`…ТабличнаяЧастьСтрока.Объект.%1`).
                // Пара без продолжения (`ДокументТабличнаяЧасть.Ссылка КАК …`) —
                // псевдоним таблицы в тексте запроса, и тогда в том же литерале
                // `…ТабличнаяЧасть.Значение.ПланСчетов` — его поле, а не тип.
                // Так же читается имя, объявленное псевдонимом (`КАК …` / `AS …`)
                // в литералах модуля, если сам литерал не аргумент конструктора
                // типа (`Тип("…ТабличнаяЧасть.Объект.Имя")`).
                let tabular = is_tabular_section_type(&low);
                if tabular && has_bare_pair(content, &format!("{g1}.{g2}")) {
                    continue;
                }
                if let Some(&canon) = ru_reftype_map().get(&low) {
                    if tabular {
                        pending.push((out.len(), low.clone(), literal_base + k));
                    }
                    out.push(make_usage(canon, &g2, None, "ref_type", lineno));
                    continue;
                }
                if let Some(&canon) = query_map().get(&low) {
                    let kind = if named {
                        "full_name_via_literal"
                    } else {
                        "query"
                    };
                    out.push(make_usage(canon, &g2, g3, kind, lineno));
                    continue;
                }
                if let Some(&canon) = en_reftype_map().get(&low) {
                    if tabular {
                        pending.push((out.len(), low.clone(), literal_base + k));
                    }
                    out.push(make_usage(canon, &g2, None, "ref_type", lineno));
                }
            }
        }

        let tail = code.trim_end_matches(is_gap);
        if !tail.is_empty() {
            prev_ends_plus = tail.ends_with('+');
        }

        // NB: каналы по строковому аргументу (голая/метод-формы
        // `ПолучитьМакет`, `ОбщийМодуль("Имя")`, «библиотеки» картинок и стиля)
        // живут в [`extract_extra_usages`]; индексатор собирает оба набора
        // через [`extract_code_usages_for_index`].
    }
    if !pending.is_empty() {
        // Псевдоним может быть объявлен в другом литерале модуля, в том числе
        // в запросе из нескольких присваиваний. Собираем литералы и
        // код вместе только в модулях, где есть потенциальная ссылка на тип ТЧ.
        let mut module_code = String::new();
        let mut conditions = Vec::new();
        let mut aliases: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        let mut last_keyword = None;
        let mut ordinal = 0;
        for ScannedLine { code, strings, .. } in lines {
            if code.trim_start().starts_with('#') && !code.contains(STRING_MARKER) {
                let mark = preprocessor_mark(code);
                if matches!(mark, Some(PP_OPEN | PP_MID)) {
                    conditions.push(preprocessor_condition(code));
                }
                module_code.extend(mark);
            } else {
                module_code.push_str(code);
            }
            module_code.push('\n');
            for literal in strings {
                let lower = literal.to_lowercase();
                for word in lower.split(|c| !is_word(c)).filter(|w| !w.is_empty()) {
                    // A query assembled across literals needs both the
                    // keyword's fragment and the name's fragment to be active.
                    if let Some(keyword) = last_keyword {
                        aliases
                            .entry(word.to_owned())
                            .or_default()
                            .push((keyword, ordinal));
                    }
                    last_keyword = matches!(word, "как" | "as").then_some(ordinal);
                }
                ordinal += 1;
            }
        }
        let mut type_args = None;
        let alias_rows: HashSet<usize> = pending
            .into_iter()
            .filter(|(_, low, literal)| {
                let Some(declarations) = aliases.get(low) else {
                    return false;
                };
                !type_args
                    .get_or_insert_with(|| TypeArguments::new(&module_code, &conditions))
                    .is_reference(*literal, declarations)
            })
            .map(|(row, _, _)| row)
            .collect();
        if !alias_rows.is_empty() {
            let mut row = 0;
            out.retain(|_| {
                row += 1;
                !alias_rows.contains(&(row - 1))
            });
        }
    }
    out
}

/// Каноническая ссылка на объект-владелец модуля по пути выгрузки:
/// `base/Catalogs/ВидыДокументовЭДО/Ext/ManagerModule.bsl` → `Catalog.ВидыДокументовЭДО`.
///
/// Модуль формы принадлежит тому же владельцу, что и объект:
/// `.../X/Forms/Ф/Ext/Form/Module.bsl` → `...X`. Берётся БЛИЖАЙШАЯ к файлу пара
/// «папка метаданных + объект» — так же работает и вложенная раскладка расширений
/// (`extensions/Расш/Catalogs/X/...`). `None` — владелец не выводится: у общих
/// модулей, общих форм и прочих объектов, которые макетов не имеют, ссылку
/// собирать не из чего.
pub fn owner_ref_from_path(rel_path: &str) -> Option<String> {
    use unicode_normalization::UnicodeNormalization;
    let parts: Vec<&str> = rel_path.split('/').collect();
    let mut found: Option<String> = None;
    for (i, seg) in parts.iter().enumerate() {
        let low = seg.to_lowercase();
        let hit = META_FORMS
            .iter()
            .find(|m| m.ru_plural.to_lowercase() == low || m.en_plural.to_lowercase() == low);
        if let (Some(m), Some(name)) = (hit, parts.get(i + 1)) {
            found = Some(format!(
                "{}.{}",
                m.canonical,
                name.nfc().collect::<String>()
            ));
        }
    }
    found
}

/// Все обращения к объектам метаданных, которые кладёт в индекс индексатор:
/// базовая ветка разбора ([`extract_code_usages`]) + дополнительные каналы
/// ([`extract_extra_usages`]).
///
/// Оба набора не пересекаются по `usage_kind`, поэтому потребители
/// (`find_references`, `get_object_profile`)
/// видят каждый канал ровно один раз, фильтруя по своему виду обращения.
///
/// `owner_ref` — владелец модуля по пути файла ([`owner_ref_from_path`]): он
/// позволяет записать ссылку на макет объекта сразу разрешённой
/// (`<Владелец>.Template.<Имя>`), не откладывая резолв на сторону потребителя.
pub fn extract_code_usages_for_index(content: &str, owner_ref: Option<&str>) -> Vec<CodeUsage> {
    let lines = scan_module(content);
    let mut out = code_usages(&lines);
    out.extend(extra_usages(&lines, owner_ref));
    out
}

/// Дополнительные каналы обращений к объектам метаданных (ТЗ C2/D1/F1b):
///
///   * `template_call` — голая форма `ПолучитьМакет("Имя")` и метод-форма с
///     приёмником-самим-объектом (`ЭтотОбъект.ПолучитьМакет`, `Объект.ПолучитьМакет`):
///     владелец макета — владелец модуля, поэтому при известном `owner_ref`
///     ссылка записывается РАЗРЕШЁННОЙ (`<Владелец>.Template.<Имя>`), а без него —
///     парой `object_ref = "Template"` + `member_path`;
///   * `common_template_call` — `ПолучитьОбщийМакет("Имя")`: общий макет
///     конфигурации, ссылка разрешается всегда (`CommonTemplate.<Имя>`);
///   * `template_call_via_manager` — `Справочники.X.ПолучитьМакет("Y")`;
///   * `template_call_via_receiver` — метод-форма с приёмником-выражением
///     (`ПолучитьМакетОбъекта(Ссылка).ПолучитьМакет("Y")`) или нераспознанным
///     идентификатором: из приёмника владельца не вывести, и при известном
///     `owner_ref` макет приписывается владельцу модуля (допущение прежнего
///     канала), а без него строка остаётся счётчиком непокрытой формы;
///   * `template_call_non_literal` — вызов макета с нераспознанной целью
///     (выражение, склейка, второй аргумент): `object_ref` = владелец модуля,
///     имя макета не записано; макеты владельца идут в корзину вычисляемых ссылок;
///   * `common_module_via_literal` — `ОбщийМодуль("Имя")`;
///   * `common_picture` / `style_item` — `БиблиотекаКартинок.X`,
///     `ЦветаСтиля.X`, `ШрифтыСтиля.X` (фильтр «метод/поле»).
///
/// Отдельная функция, а не ветка [`extract_code_usages`]: наборы различаются
/// по виду каналов (здесь — вызовы по строковому аргументу и «библиотеки»),
/// и индексатор складывает их через [`extract_code_usages_for_index`].
pub fn extract_extra_usages(content: &str, owner_ref: Option<&str>) -> Vec<CodeUsage> {
    extra_usages(&scan_module(content), owner_ref)
}

fn extra_usages(lines: &[ScannedLine], owner_ref: Option<&str>) -> Vec<CodeUsage> {
    let mut out: Vec<CodeUsage> = Vec::new();
    let mut open_module: Option<OpenModuleCall> = None;

    for (idx, ScannedLine { code, strings, .. }) in lines.iter().enumerate() {
        let lineno = idx + 1;

        // Глобальные «библиотеки» (`БиблиотекаКартинок.X`, `ЦветаСтиля.X`) —
        // пары `Идент.Идент` с фиксированной целью. Менеджеры коллекций здесь не
        // нужны: их даёт `manager` в базовой ветке.
        if code.contains('.') {
            for (g1, g2, not_a_ref) in dotted_pairs(code) {
                let low = g1.to_lowercase();
                if manager_map().contains_key(&low) {
                    continue;
                }
                if let Some(&(canon, kind)) = global_object_map().get(&low) {
                    // E4: метод коллекции (`БиблиотекаКартинок.Есть(…)`) и доступ
                    // к полю объекта (`Объект.БиблиотекаКартинок.Комментарий`) —
                    // НЕ ссылки на объекты `CommonPicture`/`StyleItem`.
                    if !not_a_ref {
                        out.push(make_usage(canon, g2, None, kind, lineno));
                    }
                }
            }
        }

        // template_call / common_template_call / *via_manager / *via_receiver —
        // вызов в реальном коде, имя макета — строковый литерал-аргумент.
        // Владелец берётся из `owner_ref` (путь модуля) для галой формы и
        // приёмника-самого-объекта; у метод-формы с менеджер-приёмником он
        // известен из приёмника; нераспознанный приёмник остаётся счётчиком.
        // Без скобки в строке вызова нет: разбирать её незачем.
        let has_call = code.contains('(');
        if has_call {
            out.extend(template_calls(code, strings, lineno, owner_ref));
        }

        // common_module_via_literal — `ОбщийМодуль("Имя")`: строковый доступ к
        // общему модулю по имени (канал общих модулей, F1b). Имя модуля уже
        // канонично (`CommonModule.<Имя>`) — резолв по файлу не нужен.
        if has_call || open_module.is_some() {
            out.extend(common_module_literals(
                code,
                strings,
                lineno,
                &mut open_module,
            ));
        }
    }
    out
}

/// Извлечь обращения к объектам метаданных из ТЕКСТА ЗАПРОСА (не из тела
/// модуля). На вход приходит сам текст запроса, без литерала вокруг него
/// (например, из `<query>` макета схемы компоновки).
///
/// Отличия от `extract_code_usages`:
///   * сопоставление только через [`query_map`] (единственная форма типа —
///     `Документ`/`Document`), менеджерных коллекций в запросах нет;
///   * `usage_kind = "query"`;
///   * третий сегмент пути, совпавший с виртуальной таблицей платформы
///     ([`QUERY_VIRTUAL_TABLES`]), не является членом объекта —
///     `member_path = None`;
///   * путь, первый сегмент которого объявлен псевдонимом таблицы
///     (`… КАК Документ`), — поле этого псевдонима, а не объект, если он стоит
///     вне позиции источника (см. [`query_code_paths`]). Псевдоним виден в
///     своей области запроса (пакет до `;`, часть `ОБЪЕДИНИТЬ`, подзапрос в
///     скобках) и во вложенных подзапросах, в том числе до места объявления.
///
/// Комментарии `// …` пропускаются. Строковые литералы внутри запроса
/// разбираются без учёта псевдонимов; `//` внутри литерала — его текст.
pub fn extract_query_usages(text: &str) -> Vec<CodeUsage> {
    let mut found: Vec<(usize, usize, String, String, Option<String>)> = Vec::new();
    let (tokens, side) = query_tokens(text);
    for (offset, line, g1, g2, g3) in query_code_paths(&tokens) {
        found.push((offset, line, g1, g2, g3));
    }
    for (offset, line, piece) in side {
        for (g1, g2, g3) in path_triples(&piece) {
            found.push((offset, line, g1, g2, g3));
        }
    }
    found.sort_by_key(|(offset, ..)| *offset);
    let mut out: Vec<CodeUsage> = Vec::new();
    for (_, line, g1, g2, g3) in found {
        let Some(&canon) = query_map().get(&g1.to_lowercase()) else {
            continue;
        };
        let member = match g3 {
            Some(t) if is_virtual_table(&t) => None,
            other => other,
        };
        out.push(make_usage(canon, &g2, member, "query", line));
    }
    out
}

/// Лексема текста запроса: слово или одиночный символ, с позицией в тексте
/// (символы) и номером строки.
struct QueryToken {
    word: Option<String>,
    sym: char,
    start: usize,
    end: usize,
    line: usize,
}

impl QueryToken {
    fn is_sym(&self, c: char) -> bool {
        self.word.is_none() && self.sym == c
    }

    /// Слово в нижнем регистре (Unicode) либо пустая строка у символа.
    fn lower(&self) -> String {
        self.word
            .as_deref()
            .map(str::to_lowercase)
            .unwrap_or_default()
    }
}

/// Лексемы кода запроса и отдельно — куски комментариев и строковых
/// литералов `(позиция, строка, текст)`, по одной строке текста на кусок.
fn query_tokens(text: &str) -> (Vec<QueryToken>, Vec<(usize, usize, String)>) {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut tokens = Vec::new();
    let mut side = Vec::new();
    let mut line = 1usize;
    let mut i = 0usize;
    // Кусок литерала одной строки текста.
    let push_side =
        |side: &mut Vec<(usize, usize, String)>, from: usize, to: usize, line: usize| {
            if to > from {
                side.push((from, line, chars[from..to].iter().collect::<String>()));
            }
        };
    while i < n {
        let c = chars[i];
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c.is_whitespace() {
            i += 1;
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            // Закомментированная часть запроса таблиц не читает.
            while i < n && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '"' {
            // Литерал запроса: кавычка внутри удваивается.
            i += 1;
            let mut st = i;
            loop {
                if i >= n {
                    push_side(&mut side, st, i, line);
                    break;
                }
                if chars[i] == '"' {
                    if chars.get(i + 1) == Some(&'"') {
                        i += 2;
                        continue;
                    }
                    push_side(&mut side, st, i, line);
                    i += 1;
                    break;
                }
                if chars[i] == '\n' {
                    push_side(&mut side, st, i, line);
                    line += 1;
                    st = i + 1;
                }
                i += 1;
            }
        } else if is_word(c) {
            let st = i;
            while i < n && is_word(chars[i]) {
                i += 1;
            }
            tokens.push(QueryToken {
                word: Some(chars[st..i].iter().collect()),
                sym: ' ',
                start: st,
                end: i,
                line,
            });
        } else {
            tokens.push(QueryToken {
                word: None,
                sym: c,
                start: i,
                end: i + 1,
                line,
            });
            i += 1;
        }
    }
    (tokens, side)
}

/// Область видимости псевдонимов: пакет до `;`, часть `ОБЪЕДИНИТЬ`,
/// подзапрос в скобках.
struct QueryScope {
    parent: Option<usize>,
    aliases: HashSet<String>,
    /// Сейчас идёт перечень таблиц (`ИЗ`, `ДЛЯ ИЗМЕНЕНИЯ`): запятая на уровне
    /// области открывает следующий источник.
    table_list: bool,
    /// Открытые внутри области скобки, не являющиеся подзапросом.
    parens: usize,
}

/// Пути `ident.ident(.ident)?` кода запроса, кроме полей псевдонимов:
/// `(позиция, строка, сегмент1, сегмент2, сегмент3)`.
///
/// Путь в позиции источника или типа — после `ИЗ`/`FROM`,
/// `СОЕДИНЕНИЕ`/`JOIN`, `ССЫЛКА`/`REFS`, `КАК`/`AS` (приведение типа),
/// `ДЛЯ ИЗМЕНЕНИЯ`, после запятой в перечне таблиц и внутри `ТИП(…)` /
/// `ЗНАЧЕНИЕ(…)` — всегда объект, даже если такое же имя объявлено
/// псевдонимом. Вне этих позиций путь, первый сегмент которого объявлен
/// псевдонимом в своей или внешней области, отбрасывается. Слово после
/// `КАК`/`AS` считается псевдонимом, только если за ним не идёт точка или
/// скобка (`ВЫРАЗИТЬ(… КАК Документ.Заказ)`, `КАК СТРОКА(10)`). Сегмент сразу
/// после точки (`Т.Поле.Документ.Дата`) началом пути не считается.
fn query_code_paths(tokens: &[QueryToken]) -> Vec<(usize, usize, String, String, Option<String>)> {
    const SOURCE_WORDS: &[&str] = &[
        "из",
        "from",
        "соединение",
        "join",
        "ссылка",
        "refs",
        "как",
        "as",
        "изменения",
        "update",
    ];
    const CLAUSE_END: &[&str] = &[
        "выбрать",
        "select",
        "где",
        "where",
        "сгруппировать",
        "group",
        "имеющие",
        "having",
        "упорядочить",
        "order",
        "индексировать",
        "index",
        "итоги",
        "totals",
        "по",
        "on",
        "поместить",
        "into",
    ];
    let mut scopes = vec![QueryScope {
        parent: None,
        aliases: HashSet::new(),
        table_list: false,
        parens: 0,
    }];
    let mut stack: Vec<usize> = vec![0];
    // Для каждой скобки: открыла ли она подзапрос.
    let mut paren_kinds: Vec<bool> = Vec::new();
    let mut token_scope = vec![0usize; tokens.len()];
    let mut source = vec![false; tokens.len()];
    // Предыдущая значимая лексема (фигурные скобки СКД прозрачны).
    let mut prev: Option<usize> = None;
    for (i, tok) in tokens.iter().enumerate() {
        let scope = *stack.last().unwrap_or(&0);
        token_scope[i] = scope;
        if tok.is_sym('{') || tok.is_sym('}') {
            continue;
        }
        if tok.word.is_some() {
            source[i] = match prev {
                Some(p) if tokens[p].word.is_some() => {
                    SOURCE_WORDS.contains(&tokens[p].lower().as_str())
                }
                Some(p) if tokens[p].is_sym(',') => {
                    scopes[scope].table_list && scopes[scope].parens == 0
                }
                Some(p) if tokens[p].is_sym('(') => p
                    .checked_sub(1)
                    .map(|q| {
                        matches!(
                            tokens[q].lower().as_str(),
                            "тип" | "type" | "значение" | "value"
                        )
                    })
                    .unwrap_or(false),
                _ => false,
            };
            let low = tok.lower();
            let alias_keyword =
                prev.is_some_and(|p| matches!(tokens[p].lower().as_str(), "как" | "as"));
            let next_is = |c: char| tokens.get(i + 1).is_some_and(|t| t.is_sym(c));
            if alias_keyword && !next_is('.') && !next_is('(') {
                scopes[scope].aliases.insert(low.clone());
            }
            if scopes[scope].parens == 0 {
                match low.as_str() {
                    "из" | "from" | "изменения" | "update" => {
                        scopes[scope].table_list = true
                    }
                    "объединить" | "union" => {
                        // Следующая часть объединения — своя область.
                        let parent = scopes[scope].parent;
                        scopes.push(QueryScope {
                            parent,
                            aliases: HashSet::new(),
                            table_list: false,
                            parens: 0,
                        });
                        let last = stack.len() - 1;
                        stack[last] = scopes.len() - 1;
                    }
                    w if CLAUSE_END.contains(&w) => scopes[scope].table_list = false,
                    _ => {}
                }
            }
        } else if tok.is_sym('(') {
            let subquery = tokens
                .get(i + 1)
                .is_some_and(|t| matches!(t.lower().as_str(), "выбрать" | "select"));
            paren_kinds.push(subquery);
            if subquery {
                scopes.push(QueryScope {
                    parent: Some(scope),
                    aliases: HashSet::new(),
                    table_list: false,
                    parens: 0,
                });
                stack.push(scopes.len() - 1);
            } else {
                scopes[scope].parens += 1;
            }
        } else if tok.is_sym(')') {
            match paren_kinds.pop() {
                Some(true) if stack.len() > 1 => {
                    stack.pop();
                }
                Some(false) => scopes[scope].parens = scopes[scope].parens.saturating_sub(1),
                _ => {}
            }
        } else if tok.is_sym(';') {
            // Новый запрос пакета — новая корневая область.
            scopes.push(QueryScope {
                parent: None,
                aliases: HashSet::new(),
                table_list: false,
                parens: 0,
            });
            stack.clear();
            stack.push(scopes.len() - 1);
            paren_kinds.clear();
        }
        prev = Some(i);
    }

    let is_alias = |scope: usize, name: &str| {
        let mut cur = Some(scope);
        while let Some(s) = cur {
            if scopes[s].aliases.contains(name) {
                return true;
            }
            cur = scopes[s].parent;
        }
        false
    };
    // Обе лексемы должны существовать: запрос может обрываться на точке
    // (`ИЗ Справочник.`), и обращение за концом массива паниковало.
    let adjacent = |a: usize, b: usize| match (tokens.get(a), tokens.get(b)) {
        (Some(x), Some(y)) => x.end == y.start,
        _ => false,
    };
    let word_at = |k: usize| tokens.get(k).and_then(|t| t.word.clone());
    let dot_at = |k: usize| tokens.get(k).is_some_and(|t| t.is_sym('.'));
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let Some(g1) = word_at(i) else {
            i += 1;
            continue;
        };
        if !(dot_at(i + 1) && adjacent(i, i + 1) && adjacent(i + 1, i + 2)) {
            i += 1;
            continue;
        }
        let Some(g2) = word_at(i + 2) else {
            i += 1;
            continue;
        };
        let mut end = i + 3;
        let mut g3 = None;
        if dot_at(end) && adjacent(end - 1, end) && adjacent(end, end + 1) {
            if let Some(w) = word_at(end + 1) {
                g3 = Some(w);
                end += 2;
            }
        }
        let after_dot = i > 0 && tokens[i - 1].is_sym('.') && adjacent(i - 1, i);
        let after_param = i > 0 && tokens[i - 1].is_sym('&') && adjacent(i - 1, i);
        let alias_field = !source[i] && is_alias(token_scope[i], &g1.to_lowercase());
        if !after_dot && !after_param && !alias_field {
            out.push((tokens[i].start, tokens[i].line, g1, g2, g3));
        }
        i = end;
    }
    out
}

/// Третий сегмент пути — виртуальная таблица платформы (регистр независимо от
/// регистра записи: имена виртуальных таблиц кириллические).
fn is_virtual_table(name: &str) -> bool {
    let low = name.to_lowercase();
    QUERY_VIRTUAL_TABLES.iter().any(|v| v.to_lowercase() == low)
}

/// Извлечь обращения к объектам метаданных из XML-ФАЙЛА выгрузки (описание
/// формы, схема, стиль, объектный XML). Понимает две формы ссылок, которые в
/// коде не встречаются (или встречаются иначе):
///
///   * `CommonPicture.<Имя>` — `<xr:Ref>CommonPicture.X</xr:Ref>` в свойствах
///     форм, `<img src="CommonPicture.X">` и пр. →
///     `object_ref = "CommonPicture.X"`, `usage_kind = "common_picture"`;
///   * `style:<Имя>` — цвет/шрифт/рамка стиля (`<TextColor>style:X</TextColor>`,
///     `<dcscor:value xsi:type="v8ui:Color">style:X</dcscor:value>`) →
///     `object_ref = "StyleItem.X"`, `usage_kind = "style_item"`.
///
/// Разбор лёгкий и построчный: цель — не структура XML, а сами ссылки, поэтому
/// ищем маркер подстрокой. Подавать `ConfigDumpInfo.xml` (опись выгрузки, где
/// перечислены ИМЕНА всех объектов, а не ссылки) НЕЛЬЗЯ — иначе каждый объект
/// «найдётся» сам на себя; этот файл отсеивает вызывающий (по имени).
///
/// `ЦветаСтиля.X`/`БиблиотекаКартинок.X` в XML не пишутся (там формы
/// `style:X`/`CommonPicture.X`), поэтому XML-разбор их не ищет.
pub fn extract_xml_usages(content: &str) -> Vec<CodeUsage> {
    let mut out: Vec<CodeUsage> = Vec::new();
    for (idx, raw) in content.split('\n').enumerate() {
        let lineno = idx + 1;
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        scan_xml_marker(
            raw,
            "CommonPicture.",
            "CommonPicture",
            "common_picture",
            lineno,
            &mut out,
        );
        scan_xml_marker(raw, "style:", "StyleItem", "style_item", lineno, &mut out);
    }
    out
}

/// Найти все вхождения `marker<Идент>` в одной строке XML и добавить обращения.
/// Идентификатор после маркера — буквы/цифры/`_` ([`is_word`]); пустой не даёт
/// обращения.
fn scan_xml_marker(
    line: &str,
    marker: &str,
    canonical: &str,
    kind: &'static str,
    lineno: usize,
    out: &mut Vec<CodeUsage>,
) {
    let mut from = 0usize;
    while let Some(pos) = line[from..].find(marker) {
        let start = from + pos + marker.len();
        let name: String = line[start..].chars().take_while(|c| is_word(*c)).collect();
        if !name.is_empty() {
            out.push(make_usage(canonical, &name, None, kind, lineno));
        }
        from = start;
        if from >= line.len() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(c: &str) -> Vec<(String, Option<String>, &'static str)> {
        extract_code_usages(c)
            .into_iter()
            .map(|u| (u.object_ref, u.member_path, u.usage_kind))
            .collect()
    }

    /// То же для дополнительных каналов ([`extract_extra_usages`]): они живут
    /// отдельно от базового разбора, потому что пересекаются с ним по входу
    /// (макеты/картинки разобраны дважды — см. `extract_code_usages_for_index`).
    fn extra_kinds(c: &str) -> Vec<(String, Option<String>, &'static str)> {
        extract_extra_usages(c, None)
            .into_iter()
            .map(|u| (u.object_ref, u.member_path, u.usage_kind))
            .collect()
    }

    /// То же для текста запроса вне строковых литералов (`extract_query_usages`).
    fn qkinds(c: &str) -> Vec<(String, Option<String>, &'static str)> {
        extract_query_usages(c)
            .into_iter()
            .map(|u| (u.object_ref, u.member_path, u.usage_kind))
            .collect()
    }

    #[test]
    fn manager_in_code() {
        let r = kinds("Док = Документы.ПриобретениеТоваровУслуг.СоздатьДокумент();");
        assert_eq!(
            r,
            vec![(
                "Document.ПриобретениеТоваровУслуг".to_string(),
                None,
                "manager"
            )]
        );
    }

    #[test]
    fn manager_name_on_the_next_line() {
        let managers = |code: &str| -> Vec<(String, usize)> {
            extract_code_usages(code)
                .into_iter()
                .filter(|u| u.usage_kind == "manager")
                .map(|u| (u.object_ref, u.line))
                .collect()
        };
        let found = [("Catalog.Склады".to_string(), 1)];
        for code in [
            "С = Справочники.\n\tСклады.ПустаяСсылка();",
            "С = Справочники\n\t.Склады\n\t.ПустаяСсылка();",
            "С = Справочники. // пояснение\n\n\t// ещё\n\tСклады;",
            "Х = Метаданные.Catalogs.\r\n\tСклады;",
        ] {
            assert_eq!(managers(code), found, "{code}");
        }
        for code in [
            "С = Справочники;\nСклады.Открыть();",
            "Если Справочники\nСклады",
            "С = Справочники\n+ Склады;",
            "С = Прочее.\n\tСклады.ПустаяСсылка();",
        ] {
            assert!(managers(code).is_empty(), "{code}");
        }
    }

    #[test]
    fn manager_ignored_in_string_and_comment() {
        // В строке и в комментарии Документы.X не должен ловиться как manager.
        assert!(kinds("Сообщить(\"Документы.Заказ внутри строки\");")
            .iter()
            .all(|(_, _, k)| *k != "manager"));
        assert!(kinds("// Документы.Заказ в комментарии").is_empty());
    }

    #[test]
    fn manager_after_metadata_prefix() {
        // `Метаданные.Справочники.X` — коллекция вторым сегментом (E-11).
        let r = kinds("Если ПравоДоступа(\"Чтение\", Метаданные.Справочники.Организации) Тогда");
        assert!(
            r.contains(&("Catalog.Организации".to_string(), None, "manager")),
            "обращение через объект Метаданные обязано попадать в индекс, получено: {r:?}"
        );
    }

    /// #167: имя объекта литералом в скобках — та же строка, что через точку.
    #[test]
    fn manager_by_name_in_brackets() {
        for (code, expected) in [
            (
                "М = Документы[\"Накладная\"].ПустаяСсылка();",
                "Document.Накладная",
            ),
            ("М = Документы[\"Накладная\"];", "Document.Накладная"),
            (
                "М = регистрысведений [ \"Цены\" ];",
                "InformationRegister.Цены",
            ),
            ("M = Catalogs[\"Goods\"].EmptyRef();", "Catalog.Goods"),
            ("M = CATALOGS[\t\"Goods\" ];", "Catalog.Goods"),
            (
                "М = Метаданные.Документы[\"Накладная\"];",
                "Document.Накладная",
            ),
            // Литерал берётся свой, а не первый в строке.
            (
                "Сообщить(\"Текст\"); М = Документы[\"Накладная\"];",
                "Document.Накладная",
            ),
        ] {
            let found = extract_code_usages_for_index(code, None);
            let (kind, name) = expected.split_once('.').unwrap();
            let usage = make_usage(kind, name, None, "manager", 1);
            assert_eq!(found, [usage], "{code}");
        }
    }

    #[test]
    fn manager_in_brackets_ignored_without_single_name_literal() {
        for code in [
            // Переменная и выражение.
            "М = Документы[Имя];",
            "M = Catalogs[Name];",
            "М = Документы[\"Накладная\" + Суффикс];",
            "М = Документы[Префикс + \"Накладная\"];",
            // Поле другого объекта и чужая коллекция.
            "М = Форма.Документы[\"Накладная\"];",
            "M = Form.Catalogs[\"Goods\"];",
            "М = Форма.Метаданные.Документы[\"Накладная\"];",
            "М = МоиДокументы[\"Накладная\"];",
            // Комментарий и текст внутри литерала.
            "// М = Документы[\"Накладная\"];",
            "С = \"Документы[\"\"Накладная\"\"]\";",
            // Литерал не похож на имя.
            "М = Документы[\"\"];",
            "М = Документы[\"Два слова\"];",
            "М = Документы[\"1\"];",
        ] {
            let found = extract_code_usages_for_index(code, None);
            assert!(found.is_empty(), "{code}: {found:?}");
        }
    }

    #[test]
    fn manager_document_journal_and_filter_criterion() {
        // Категории, которых раньше не было в таблице форм (E-10).
        let r = kinds("Ж = ЖурналыДокументов.ЖурналОпераций.СоставДокументов(\"X\");");
        assert_eq!(
            r,
            vec![(
                "DocumentJournal.ЖурналОпераций".to_string(),
                None,
                "manager"
            )]
        );
        let r = kinds("Т = КритерииОтбора.СвязанныеДокументы.Состав;");
        assert_eq!(
            r,
            vec![(
                "FilterCriterion.СвязанныеДокументы".to_string(),
                None,
                "manager"
            )]
        );
        let r = kinds("П = Последовательности.ПартииТоваров.СоздатьНаборЗаписей();");
        assert_eq!(
            r,
            vec![("Sequence.ПартииТоваров".to_string(), None, "manager")]
        );
    }

    #[test]
    fn ref_type_ru_in_string() {
        let r = kinds("Т = Тип(\"СправочникСсылка.Контрагенты\");");
        assert_eq!(
            r,
            vec![("Catalog.Контрагенты".to_string(), None, "ref_type")]
        );
    }

    /// Русские типы по синтакс-помощнику: `…Список`, `…Выборка`, объект и менеджер
    /// отчёта и обработки, менеджер константы — как их английские пары.
    #[test]
    fn ref_type_ru_full_set_from_syntax_helper() {
        for (src, expected) in [
            (
                "Т = Тип(\"ОбработкаОбъект.Загрузка\");",
                "DataProcessor.Загрузка",
            ),
            ("Т = Тип(\"ОтчетМенеджер.Продажи\");", "Report.Продажи"),
            (
                "Т = Тип(\"КонстантаМенеджер.ВалютаУчета\");",
                "Constant.ВалютаУчета",
            ),
            (
                "Т = Тип(\"СправочникВыборка.Контрагенты\");",
                "Catalog.Контрагенты",
            ),
            (
                "Т = Тип(\"РегистрСведенийСписок.Цены\");",
                "InformationRegister.Цены",
            ),
        ] {
            assert_eq!(
                kinds(src),
                vec![(expected.to_string(), None, "ref_type")],
                "{src}"
            );
        }
    }

    /// Менеджер записи регистра сведений, менеджер значения константы и типы
    /// табличных частей — в русском и английском вариантах. У типа табличной части
    /// объект — второй сегмент, имя табличной части в ссылку не идёт.
    #[test]
    fn ref_type_record_manager_value_manager_and_tabular_sections() {
        for (src, expected) in [
            (
                "Т = Тип(\"РегистрСведенийМенеджерЗаписи.Цены\");",
                "InformationRegister.Цены",
            ),
            (
                "T = Type(\"InformationRegisterRecordManager.Prices\");",
                "InformationRegister.Prices",
            ),
            (
                "Т = Тип(\"КонстантаМенеджерЗначения.ВалютаУчета\");",
                "Constant.ВалютаУчета",
            ),
            (
                "T = Type(\"ConstantValueManager.Currency\");",
                "Constant.Currency",
            ),
            (
                "Т = Тип(\"ДокументТабличнаяЧастьСтрока.Заказ.Товары\");",
                "Document.Заказ",
            ),
            (
                "Т = Тип(\"СправочникТабличнаяЧасть.Товары.Штрихкоды\");",
                "Catalog.Товары",
            ),
            (
                "Т = Тип(\"ОбработкаТабличнаяЧастьСтрока.Загрузка.Строки\");",
                "DataProcessor.Загрузка",
            ),
            (
                "T = Type(\"CatalogTabularSectionRow.Products.Barcodes\");",
                "Catalog.Products",
            ),
            (
                "T = Type(\"DocumentTabularSection.Order.Goods\");",
                "Document.Order",
            ),
            (
                "Шаблон = \"ОбработкаТабличнаяЧастьСтрока.Загрузка.%1\";",
                "DataProcessor.Загрузка",
            ),
        ] {
            assert_eq!(
                kinds(src),
                vec![(expected.to_string(), None, "ref_type")],
                "{src}"
            );
        }
        // Псевдоним таблицы в тексте запроса, названный как тип табличной
        // части, и его поле через точку — не обращение к объекту
        // `Ссылка`/`Ref`/`Value`.
        for src in [
            "Т = \"ВЫБРАТЬ\n|\tДокументТабличнаяЧасть.Ссылка КАК Ссылка\";",
            "Q = \"SELECT\n|\tCatalogTabularSection.Ref AS Item,\n|\tCatalogTabularSectionRow.Value\";",
            "Q = \"CASE WHEN VALUETYPE(CatalogTabularSection.Value) = &T THEN CatalogTabularSection.Value.Owner END\";",
            "Т = \"ВЫБРАТЬ ДокументТабличнаяЧасть.Ссылка, документтабличнаячасть.Ссылка.Владелец\";",
        ] {
            assert!(
                kinds(src).iter().all(|(_, _, kind)| *kind != "ref_type"),
                "{src}: {:?}",
                kinds(src)
            );
        }
    }

    #[test]
    fn constructor_argument_survives_long_preprocessor_conditions() {
        let alias = "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";";
        let target = "\"CatalogTabularSection.Products.Barcodes\"";
        for count in [8, 9, 32] {
            for operator in [" Or ", " And "] {
                let condition = (0..count)
                    .map(|symbol| format!("Flag{symbol}"))
                    .collect::<Vec<_>>()
                    .join(operator);
                let src = format!(
                    "{alias}\nX = Type(\n#If {condition} Then\n{target}\n#Else\n\"Number\"\n#EndIf\n);"
                );
                let refs: Vec<_> = kinds(&src)
                    .into_iter()
                    .filter(|(_, _, kind)| *kind == "ref_type")
                    .collect();
                assert_eq!(
                    refs,
                    [("Catalog.Products".to_string(), None, "ref_type")],
                    "{condition}"
                );
            }
        }
    }

    #[test]
    fn type_constructor_receiver_is_checked_after_preprocessing() {
        let alias = "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";";
        let target = "\"CatalogTabularSection.Products.Barcodes\"";
        for (prefix, has_type) in [
            ("Factory.\n#If Server Then\n#EndIf", false),
            ("#If Server Then\nFactory.\n#EndIf", false),
            ("Factory.\n#Delete\nUnused\n#EndDelete", false),
            ("#Delete\nFactory.\n#EndDelete", true),
            (
                "#If Server Then\n#If Not Server Then\nFactory.\n#EndIf\n#EndIf",
                true,
            ),
            (
                "Factory.\n#If Server Then\nType(\"Number\");\n#EndIf",
                false,
            ),
        ] {
            let src = format!("{alias}\nX =\n{prefix}\nType({target});");
            let refs: Vec<_> = kinds(&src)
                .into_iter()
                .filter(|(_, _, kind)| *kind == "ref_type")
                .collect();
            assert_eq!(refs.len(), usize::from(has_type), "{src}: {refs:?}");
        }
    }

    /// Псевдоним, объявленный через `AS` / `КАК`, и его поле через точку — не тип
    /// табличной части, в том числе когда объявление в другой строке запроса.
    #[test]
    fn tabular_section_alias_declared_with_as_is_not_a_type() {
        for src in [
            "Q = \"SELECT CatalogTabularSection.Owner.Description FROM Catalog.Products AS CatalogTabularSection\";",
            "Q = \"SELECT\n|\tCatalogTabularSection.Owner.Description\n|FROM\n|\tCatalog.Products AS CatalogTabularSection\";",
            "Т = \"ВЫБРАТЬ\n|\tДокументТабличнаяЧасть.Ссылка.Дата\n|ИЗ\n|\tДокумент.Заказ.Товары КАК ДокументТабличнаяЧасть\";",
        ] {
            assert!(
                kinds(src).iter().all(|(_, _, kind)| *kind != "ref_type"),
                "{src}: {:?}",
                kinds(src)
            );
        }
        assert_eq!(
            kinds("T = Type(\"CatalogTabularSection.Products.Barcodes\");"),
            vec![("Catalog.Products".to_string(), None, "ref_type")]
        );
        assert!(
            kinds(
                "Q = \"SELECT CatalogTabularSection.Owner.Description \"\n\
                   + \"FROM Catalog.Products AS CatalogTabularSection\";"
            )
            .iter()
            .all(|(_, _, kind)| *kind != "ref_type"),
            "псевдоним объявлен в другой части сцепления того же запроса"
        );
        // Запрос, собранный несколькими присваиваниями: поле псевдонима до его
        // объявления и после.
        for src in [
            "Q = \"SELECT CatalogTabularSection.Owner.Description \";\n\
             Q = Q + \"FROM Catalog.Products AS CatalogTabularSection\";",
            "Текст = \"ВЫБРАТЬ 1 ИЗ Документ.Заказ.Товары КАК ДокументТабличнаяЧасть\";\n\
             Текст = Текст + \" ГДЕ ДокументТабличнаяЧасть.Ссылка.Дата > &Дата\";",
            // Литерал из одних имён - тоже часть текста запроса, а не тип.
            "Q = \"SELECT \";\n\
             Q = Q + \"CatalogTabularSection.Owner.Description\";\n\
             Q = Q + \" FROM Catalog.Products AS CatalogTabularSection\";",
            "Q = \"SELECT \" + \"CatalogTabularSection.Owner.Description, CatalogTabularSection.Owner.Code\" \
             + \" FROM Catalog.Products AS CatalogTabularSection\";",
            "Q = StrTemplate(\"SELECT %1 FROM Catalog.Products AS CatalogTabularSection\", \
             \"CatalogTabularSection.Owner.Description\");",
            "F = New DataCompositionField(\"CatalogTabularSection.Owner.Description\");\n\
             Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";",
            // Псевдоним в литерале без точки.
            "Q = \"SELECT CatalogTabularSection.Owner.Description FROM \" + Table + \" AS CatalogTabularSection\";",
            // Метод объекта и литерал, продолженный сцеплением, - не имя типа.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Factory.Type(\"CatalogTabularSection.Owner.Description\");",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Type(\"CatalogTabularSection.Owner.Description\" + Suffix);",
            // Метод объекта при любом форматировании.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Factory . Type(\"CatalogTabularSection.Owner.Description\");",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Factory.\n\
             Type(\"CatalogTabularSection.Owner.Description\");",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Factory\n\
             .Type(\"CatalogTabularSection.Owner.Description\");",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Factory. // method\n\
             Type(\"CatalogTabularSection.Owner.Description\");",
            // Ветка препроцессора со сцеплением - не имя типа.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Type(\n\
             #If Server Then\n\
             \"Number\"\n\
             #Else\n\
             \"CatalogTabularSection.Owner.Description\" + Suffix\n\
             #EndIf\n\
             );",
            // Многострочный литерал - не имя типа.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Type(\"CatalogTabularSection.Owner.Description\n\
             |Text\");",
            // Четвёртый аргумент `TypeDescription` - квалификаторы, не типы.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = New TypeDescription(Base, , , \"CatalogTabularSection.Owner.Description\");",
            // Сцепление после `#EndIf` и в `#Insert` приписано к литералу.
            "Suffix = \"\";\n\
             Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #Else\n\
             \"Number\"\n\
             #EndIf\n\
             + Suffix\n\
             );",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Type(\"CatalogTabularSection.Owner.Description\"\n\
             #Insert\n\
             + Suffix\n\
             #EndInsert\n\
             );",
            "Suffix = \"\";\n\
             Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #Else\n\
             \"Number\"\n\
             #EndIf\n\
             #Insert\n\
             + Suffix\n\
             #EndInsert\n\
             );",
            // Сцепление в ветке приписано и к литералу вне веток.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Type(\"CatalogTabularSection.Owner.Description\"\n\
             #If Server Then\n\
             + Suffix\n\
             #EndIf\n\
             );",
            // Запятая вложенного вызова не делит аргументы конструктора.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = New TypeDescription(F(A, \"CatalogTabularSection.Owner.Description\"));",
            // Вложенный `#If` внутри аргумента не разбирается.
            "Suffix = \"\";\n\
             Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Type(\n\
             #If Server Then\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #Else\n\
             \"Number\"\n\
             #EndIf\n\
             + Suffix\n\
             #Else\n\
             \"String\"\n\
             #EndIf\n\
             );",
            // Литерал во вложенном вызове - не аргумент конструктора.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Type(Name(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #EndIf\n\
             ));",
            // Сцепление на следующей строке.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             X = Type(\"CatalogTabularSection.Owner.Description\"\n\
             + Suffix);",
        ] {
            assert!(
                kinds(src).iter().all(|(_, _, kind)| *kind != "ref_type"),
                "{src}: {:?}",
                kinds(src)
            );
        }
        // Тот же запрос: тело на строке заголовка метода, перенос после точки,
        // препроцессор и маркеры правки внутри сцепления.
        for src in [
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\"\n\
             #Delete\n\
             + \" WHERE 1 = 1\";\n\
             #EndDelete\n\
             #Insert\n\
             + \" WHERE CatalogTabularSection.Owner.Description = 1\";\n\
             #EndInsert",
            "Q = \"SELECT CatalogTabularSection.Owner.Description \" + Async + \
             \" FROM Catalog.Products AS CatalogTabularSection\";",
            "X = 1;\n\
             #If Server Then\n\
             Q = \"SELECT 1 \"\n\
             #Delete\n\
             #Else\n\
             Q = \"SELECT CatalogTabularSection.Owner.Description \"\n\
             #EndDelete\n\
             #EndIf\n\
             \t+ \"FROM Catalog.Products AS CatalogTabularSection\";",
            "Q = \"SELECT CatalogTabularSection.Owner.Description \"\n\
             #If Server Then\n\
             \t+ \"FROM Catalog.Products AS X\";\n\
             Q = \"SELECT 1 \"\n\
             #EndIf\n\
             \t+ \"FROM Catalog.Products AS CatalogTabularSection\";",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\"\n\
             #If Server Then\n\
             \t+ \" WHERE 1 = 1\";\n\
             #Else\n\
             \t+ \" WHERE CatalogTabularSection.Owner.Description = &Name\";\n\
             #EndIf",
            "#If Server Then\n\
             X = 1;\n\
             Q = \"SELECT 1 \"\n\
             #Else\n\
             Q = \"SELECT CatalogTabularSection.Owner.Description \"\n\
             #EndIf\n\
             \t+ \"FROM Catalog.Products AS CatalogTabularSection\";",
            "Procedure P() Q = \"SELECT CatalogTabularSection.Owner.Description \"\n\
             \t+ \"FROM Catalog.Products AS CatalogTabularSection\";\n\
             EndProcedure",
            "Q = \"SELECT CatalogTabularSection.Owner.Description \" + Parts.\n\
             \tIf + \"FROM Catalog.Products AS CatalogTabularSection\";",
            "Q = \"SELECT CatalogTabularSection.Owner.Description \"\n\
             #If Server Then\n\
             \t+ \"FROM Catalog.Products AS CatalogTabularSection\"\n\
             #EndIf\n\
             \t;",
            "Т = \"ВЫБРАТЬ ДокументТабличнаяЧасть.Ссылка.Дата \"\n\
             #Вставка\n\
             \t+ \"ИЗ Документ.Заказ.Товары КАК ДокументТабличнаяЧасть\"\n\
             #КонецВставки\n\
             \t;",
        ] {
            assert!(
                kinds(src).iter().all(|(_, _, kind)| *kind != "ref_type"),
                "{src}: {:?}",
                kinds(src)
            );
        }
    }

    /// Аргумент разбирается в каждом варианте условий `#Если`, при котором
    /// действует сам вызов: сцепление в другом блоке, который может действовать
    /// вместе с литералом, приписано к нему так же, как сцепление в его
    /// собственной ветке, а блоки со взаимоисключающими условиями — те же ветки
    /// одного блока. Вариант, в котором блок вокруг вызова его исключает, не
    /// считается. Одиночный литерал в ветке остаётся именем типа.
    #[test]
    fn concatenation_in_another_preprocessor_block_is_not_a_type() {
        let head = "Procedure P()\n\
                    Suffix = \"NamePart\";\n\
                    Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n";
        for body in [
            "X = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #Else\n\
             \"Number\"\n\
             #EndIf\n\
             #If Server Then\n\
             + Suffix\n\
             #EndIf\n\
             );",
            "X = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             + Suffix\n\
             #Else\n\
             \"Number\"\n\
             #EndIf\n\
             );",
            // Граница аргумента в ветке: без `Server` первый аргумент —
            // литерал со сцеплением.
            "X = New TypeDescription(\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #If Server Then\n\
             , \"Number\"\n\
             #EndIf\n\
             + Suffix\n\
             );",
            "X = Type(\"CatalogTabularSection.Owner.Description\"\n\
             #If Server Then\n\
             );\n\
             #Else\n\
             + Suffix);\n\
             #EndIf",
            // Вложенный `#If` в ветке литерала, сцепление после него.
            "X = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #If Client Then\n\
             #EndIf\n\
             + Suffix\n\
             #Else\n\
             \"Number\"\n\
             #EndIf\n\
             );",
            // Строки препроцессора между `Type` и скобкой не сдвигают условия
            // блоков внутри вызова.
            "X = Type\n\
             #If Not Server Then\n\
             #Else\n\
             #EndIf\n\
             (\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #Else\n\
             \"Number\"\n\
             #EndIf\n\
             #If Server Then\n\
             + Suffix\n\
             #EndIf\n\
             );",
            // Независимые символы: оба блока могут действовать вместе.
            "X = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #EndIf\n\
             #If Not Client Then\n\
             + Suffix\n\
             #EndIf\n\
             );",
            // Условие, которое не разобрано, — отдельный символ.
            "X = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #EndIf\n\
             #If Not (Server Then\n\
             + Suffix\n\
             #EndIf\n\
             );",
            // В другом варианте тот же литерал — четвёртый аргумент
            // (квалификаторы), а не тип.
            "X = New TypeDescription(\n\
             #If Server Then\n\
             Source, Added, Removed,\n\
             #EndIf\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             );",
            // Имя конструктора только в одной ветке, скобка общая.
            "#If Server Then\n\
             X = Type\n\
             #Else\n\
             X = Format\n\
             #EndIf\n\
             (\"CatalogTabularSection.Owner.Description\");",
            // Скобки в ветках, литерал общий: в другом варианте он аргумент
            // другого вызова.
            "#If Server Then\n\
             X = Type(\n\
             #Else\n\
             X = Format(\n\
             #EndIf\n\
             \"CatalogTabularSection.Owner.Description\");",
            // Имя только в ветке: без `Server` остаются скобки-группировка.
            "X =\n\
             #If Server Then\n\
             Type\n\
             #EndIf\n\
             (\"CatalogTabularSection.Owner.Description\");",
            // Пустая первая ветка, скобка сразу в `#Else`: с `Server` литерал
            // сцеплен во втором блоке.
            "X = Type(\"CatalogTabularSection.Owner.Description\"\n\
             #If Server Then\n\
             #Else\n\
             )\n\
             #EndIf\n\
             #If Server Then\n\
             + Suffix)\n\
             #EndIf\n\
             ;",
            // Вызов не закрыт до конца инструкции.
            "X = New TypeDescription(\"CatalogTabularSection.Owner.Description\",;",
            // Без блока вокруг вызова сцепление достижимо.
            "X = Type(\"CatalogTabularSection.Owner.Description\"\n\
             #If Not Server Then\n\
             + Suffix\n\
             #EndIf\n\
             );",
            // Литерал в другом блоке тоже стоит рядом с литералом.
            "X = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #EndIf\n\
             #If Client Then\n\
             \"Number\"\n\
             #EndIf\n\
             );",
        ] {
            let src = format!("{head}{body}\nEndProcedure");
            assert!(
                kinds(&src).iter().all(|(_, _, kind)| *kind != "ref_type"),
                "{src}: {:?}",
                kinds(&src)
            );
        }
        for body in [
            "X = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #Else\n\
             \"Number\"\n\
             #EndIf\n\
             );",
            "X = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #Else\n\
             \"Number\" + Suffix\n\
             #EndIf\n\
             #If Server Then\n\
             // no concatenation\n\
             #EndIf\n\
             );",
            // Условия первого аргумента не относятся ко второму.
            "X = New TypeDescription(\n\
             #If A1 Or A2 Or A3 Or A4 Or A5 Or A6 Or A7 Or A8 Or A9 Or A10 \
             Or A11 Or A12 Or A13 Or A14 Or A15 Or A16 Or A17 Then\n\
             #EndIf\n\
             \"String\",\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             );",
            // `#If … #Else`, разбитый на два блока со взаимоисключающими
            // условиями, в любом порядке блоков.
            "X = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #EndIf\n\
             #If Not Server Then\n\
             \"Number\"\n\
             #EndIf\n\
             );",
            "X = Type(\n\
             #If Not Server Then\n\
             \"Number\"\n\
             #EndIf\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #EndIf\n\
             );",
            "X = Type(\n\
             #Если Сервер Или ВнешнееСоединение Тогда\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #КонецЕсли\n\
             #If Not Server And Not ExternalConnection Then\n\
             \"Number\"\n\
             #EndIf\n\
             );",
            // Блок вокруг вызова исключает ветку со сцеплением.
            "#If Server Then\n\
             X = Type(\"CatalogTabularSection.Owner.Description\"\n\
             #If Not Server Then\n\
             + Suffix\n\
             #EndIf\n\
             );\n\
             #EndIf",
            // `;` в соседней ветке инструкцию с литералом не кончает.
            "#If Server Then\n\
             X = Type(\n\
             #Else\n\
             Z = 0;\n\
             X = Type(\n\
             #EndIf\n\
             \"CatalogTabularSection.Owner.Description\");",
            // Скобки в ветках, в обеих — конструктор типа.
            "#If Server Then\n\
             X = Type(\n\
             #Else\n\
             X = New TypeDescription(Base,\n\
             #EndIf\n\
             \"CatalogTabularSection.Owner.Description\");",
            // `#Insert` — обычный код, а не ветка.
            "#Insert\n\
             X = Type(\n\
             #EndInsert\n\
             \"CatalogTabularSection.Owner.Description\");",
            // Ближайший вызов — вложенный, литерал — аргумент внешнего.
            "#If Server Then\n\
             Y = 1;\n\
             #EndIf\n\
             X = New TypeDescription(Type(\"Number\"), \"CatalogTabularSection.Owner.Description\");",
            // Имя конструктора в обеих ветках, скобка общая.
            "#If Server Then\n\
             X = Type\n\
             #Else\n\
             X = Тип\n\
             #EndIf\n\
             (\"CatalogTabularSection.Owner.Description\");",
            // Вложенный `#If` с тем же условием в ветке аргумента.
            "X = Type(\n\
             #If Server Then\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #EndIf\n\
             #Else\n\
             \"Number\"\n\
             #EndIf\n\
             );",
            // Условие, которое не разобрано, может быть ложным.
            "X = Type(\n\
             #If Not (Server Then\n\
             \"Number\"\n\
             #Else\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #EndIf\n\
             );",
            // Сцепление только там, где литерала нет.
            "X = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Owner.Description\"\n\
             #ElsIf Client Then\n\
             \"Number\"\n\
             #EndIf\n\
             #If Not Server Then\n\
             + Suffix\n\
             #EndIf\n\
             );",
        ] {
            let src = format!("{head}{body}\nEndProcedure");
            assert!(
                kinds(&src)
                    .iter()
                    .any(|(name, _, kind)| name == "Catalog.Owner" && *kind == "ref_type"),
                "{src}: {:?}",
                kinds(&src)
            );
        }
    }

    /// Случайные модули с `#If` вокруг процедуры, вокруг оператора, между
    /// `Type` и скобкой и внутри аргумента, в том числе вложенными, против
    /// развёртки препроцессора всего модуля по всем значениям символов. Эталон
    /// не знает правила: каждая развёртка (строки директив и выключенных веток
    /// пусты, номера строк те же) разобрана `extract_code_usages`, где
    /// препроцессора уже нет. Ссылка ожидается, если её дают все развёртки, в
    /// которых есть её строка, и такая развёртка есть. Модули, где какая-то
    /// развёртка — неверный BSL (два операнда подряд, `+` в начале аргумента),
    /// пропускаются.
    #[test]
    fn type_argument_matches_preprocessor_expansion() {
        const LITERAL: &str = "\"CatalogTabularSection.Products.Barcodes\"";
        const ATOMS: [&str; 6] = [LITERAL, LITERAL, "\"Number\"", "+ Suffix", "+ \"Part\"", ""];
        type Test = fn(&[bool; 3]) -> bool;
        const CONDITIONS: [(&str, Test); 8] = [
            ("Server", |v| v[0]),
            ("Not Server", |v| !v[0]),
            ("Клиент", |v| v[1]),
            ("НЕ Клиент", |v| !v[1]),
            ("ExternalConnection", |v| v[2]),
            ("Server And Not Client", |v| v[0] && !v[1]),
            ("Сервер ИЛИ ВнешнееСоединение", |v| v[0] || v[2]),
            ("Not (Server Or Client)", |v| !(v[0] || v[1])),
        ];
        /// Строки модуля: текст и ветки `(блок, ветка)` вокруг строки
        /// (`None` — строка препроцессора); условия веток блоков (`None` —
        /// `#Else`).
        type Guard = Vec<(usize, usize)>;
        type Body<'a> = dyn FnMut(&mut Gen, &mut Module, &[(usize, usize)]) + 'a;
        struct Module {
            lines: Vec<(String, Option<Guard>)>,
            blocks: Vec<Vec<Option<usize>>>,
        }
        struct Gen {
            seed: u64,
        }
        impl Gen {
            fn next(&mut self, m: usize) -> usize {
                self.seed = self
                    .seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (self.seed >> 33) as usize % m
            }
            /// Блок `#If` из 1–3 веток, содержимое каждой даёт `body`.
            fn block(&mut self, m: &mut Module, guard: &[(usize, usize)], body: &mut Body) {
                let id = m.blocks.len();
                m.blocks.push(Vec::new());
                let count = 1 + self.next(3);
                for branch in 0..count {
                    let condition = if branch > 0 && branch == count - 1 && self.next(2) == 0 {
                        None
                    } else {
                        Some(self.next(CONDITIONS.len()))
                    };
                    let line = match condition {
                        None => "#Else".to_string(),
                        Some(k) if branch == 0 => format!("#If {} Then", CONDITIONS[k].0),
                        Some(k) => format!("#ElsIf {} Then", CONDITIONS[k].0),
                    };
                    m.lines.push((line, None));
                    m.blocks[id].push(condition);
                    let mut inner = guard.to_vec();
                    inner.push((id, branch));
                    body(self, m, &inner);
                }
                m.lines.push(("#EndIf".into(), None));
            }
            fn argument(&mut self, m: &mut Module, guard: &[(usize, usize)], depth: usize) {
                for _ in 0..1 + self.next(3) {
                    if depth >= 2 || self.next(10) < 4 {
                        let atom = ATOMS[self.next(ATOMS.len())];
                        m.lines.push((atom.into(), Some(guard.to_vec())));
                    } else {
                        self.block(m, guard, &mut |g, m, inner| g.argument(m, inner, depth + 1));
                    }
                }
            }
            fn call(&mut self, m: &mut Module, guard: &[(usize, usize)]) {
                let head = ["X = Type", "X = Тип"][self.next(2)];
                m.lines.push((head.into(), Some(guard.to_vec())));
                if self.next(5) == 0 {
                    self.block(m, guard, &mut |_, m, inner| {
                        m.lines.push(("// between".into(), Some(inner.to_vec())))
                    });
                }
                m.lines.push(("(".into(), Some(guard.to_vec())));
                self.argument(m, guard, 0);
                m.lines.push((");".into(), Some(guard.to_vec())));
            }
            fn statements(&mut self, m: &mut Module, guard: &[(usize, usize)], depth: usize) {
                for _ in 0..1 + self.next(2) {
                    match self.next(4) {
                        0 if depth < 2 => self.block(m, guard, &mut |g, m, inner| {
                            g.statements(m, inner, depth + 1)
                        }),
                        1 => m.lines.push(("Y = 1;".into(), Some(guard.to_vec()))),
                        _ => self.call(m, guard),
                    }
                }
            }
            fn procedure(&mut self, m: &mut Module, guard: &[(usize, usize)]) {
                for line in [
                    "Procedure P()",
                    "Suffix = \"NamePart\";",
                    "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";",
                ] {
                    m.lines.push((line.into(), Some(guard.to_vec())));
                }
                self.statements(m, guard, 0);
                m.lines.push(("EndProcedure".into(), Some(guard.to_vec())));
            }
        }
        let refs = |text: &str| -> HashSet<usize> {
            extract_code_usages(text)
                .into_iter()
                .filter(|u| u.usage_kind == "ref_type" && u.object_ref == "Catalog.Products")
                .map(|u| u.line)
                .collect()
        };
        let mut generator = Gen { seed: 20_261_209 };
        let mut checked = 0;
        let mut expected_refs = 0;
        while checked < 400 {
            let mut m = Module {
                lines: Vec::new(),
                blocks: Vec::new(),
            };
            if generator.next(4) == 0 {
                generator.block(&mut m, &[], &mut |g, m, inner| g.procedure(m, inner));
            } else {
                generator.procedure(&mut m, &[]);
            }
            let src: String = m.lines.iter().map(|(l, _)| format!("{l}\n")).collect();
            let mut expansions: Vec<(String, HashSet<usize>)> = Vec::new();
            let mut valid = true;
            for values in 0..8u8 {
                let v = [values & 1 != 0, values & 2 != 0, values & 4 != 0];
                let selected: Vec<Option<usize>> = m
                    .blocks
                    .iter()
                    .map(|b| b.iter().position(|c| c.is_none_or(|k| CONDITIONS[k].1(&v))))
                    .collect();
                let active = |guard: &Option<Guard>| {
                    guard
                        .as_ref()
                        .is_some_and(|g| g.iter().all(|(b, k)| selected[*b] == Some(*k)))
                };
                let mut text = String::new();
                let mut lines = HashSet::new();
                // Аргумент вызова в развёртке: операнд, затем только `+ …`.
                let mut argument: Option<Vec<&str>> = None;
                for (no, (line, guard)) in m.lines.iter().enumerate() {
                    if !active(guard) || line.is_empty() {
                        text.push('\n');
                        continue;
                    }
                    text.push_str(line);
                    text.push('\n');
                    lines.insert(no + 1);
                    match line.as_str() {
                        "(" => argument = Some(Vec::new()),
                        ");" => {
                            let atoms = argument.take().unwrap_or_default();
                            valid &= atoms.first().is_some_and(|a| !a.starts_with('+'))
                                && atoms[1..].iter().all(|a| a.starts_with('+'));
                        }
                        l if l.starts_with("//") => {}
                        l => {
                            if let Some(atoms) = argument.as_mut() {
                                atoms.push(l);
                            }
                        }
                    }
                }
                expansions.push((text, lines));
            }
            if !valid {
                continue;
            }
            checked += 1;
            let found: Vec<HashSet<usize>> = expansions.iter().map(|(t, _)| refs(t)).collect();
            let live: HashSet<usize> = expansions
                .iter()
                .flat_map(|(_, l)| l.iter().copied())
                .collect();
            let mut want: Vec<usize> = found
                .iter()
                .flatten()
                .copied()
                .filter(|line| {
                    expansions
                        .iter()
                        .zip(&found)
                        .filter(|((_, lines), _)| lines.contains(line))
                        .all(|(_, refs)| refs.contains(line))
                })
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            want.sort_unstable();
            expected_refs += want.len();
            // Строки, которых нет ни в одной развёртке (мёртвый код), правило
            // `Type()` не касается.
            let mut got: Vec<usize> = refs(&src)
                .into_iter()
                .filter(|l| live.contains(l))
                .collect();
            got.sort_unstable();
            assert_eq!(got, want, "module:\n{src}");
        }
        assert!(expected_refs > 50, "{expected_refs}");
    }

    #[test]
    fn tabular_type_alias_is_scoped_to_its_preprocessor_variants() {
        const QUERY: &str = "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";";
        const TYPE: &str = "X = \"CatalogTabularSection.Products.Barcodes\";";
        for (src, expected) in [
            (format!("#Delete\n{QUERY}\n#EndDelete\n{TYPE}"), vec![4]),
            (format!("#If Server Then\n{QUERY}\n#Else\n{TYPE}\n#EndIf"), vec![4]),
            (format!("#If Server And Not Server Then\n{QUERY}\n#EndIf\n{TYPE}"), vec![4]),
            (format!("#If Server Then\n{QUERY}\n#EndIf\n{TYPE}"), vec![]),
            (
                format!("#If Server Then\n{QUERY}\nX = Type(\"CatalogTabularSection.Products.Barcodes\");\n#Else\n{TYPE}\n#EndIf"),
                vec![3, 5],
            ),
            (
                format!("#If Server Then\nQ = \"SELECT 1 FROM Catalog.Products AS\";\n#Else\nQ = Q + \"CatalogTabularSection\";\n{TYPE}\n#EndIf"),
                vec![5],
            ),
        ] {
            let actual: Vec<_> = extract_code_usages(&src)
                .into_iter()
                .filter(|row| row.usage_kind == "ref_type" && row.object_ref == "Catalog.Products")
                .map(|row| row.line)
                .collect();
            assert_eq!(actual, expected, "{src}");
        }
    }

    #[test]
    fn preprocessor_condition_parses_operators_and_russian_names() {
        let sym = |name: &str| Box::new(Condition::Symbol(name.to_string()));
        assert_eq!(
            preprocessor_condition("#Если НЕ (Сервер ИЛИ Клиент) И ВебКлиент Тогда"),
            Some(Condition::And(
                Box::new(Condition::Not(Box::new(Condition::Or(
                    sym("server"),
                    sym("client")
                )))),
                sym("webclient"),
            ))
        );
        assert_eq!(
            preprocessor_condition("#If Server Or Client And WebClient Then"),
            Some(Condition::Or(
                sym("server"),
                Box::new(Condition::And(sym("client"), sym("webclient"))),
            ))
        );
        assert_eq!(preprocessor_condition("#Else"), Some(Condition::True));
        assert_eq!(preprocessor_condition("#If Not (Server Then"), None);
        assert_eq!(preprocessor_condition("#If Server"), None);
    }

    /// Псевдоним скрывает только поле в тексте запроса: литерал, который целиком
    /// равен имени типа, остаётся ссылкой, даже если то же имя стоит после `AS`
    /// в комментарии, в другом запросе или в соседнем аргументе.
    #[test]
    fn query_alias_does_not_hide_type_in_another_literal() {
        let ty = vec![("Catalog.Products".to_string(), None, "ref_type")];
        for src in [
            "// The old query introduced it as CatalogTabularSection.\n\
             T = Type(\"CatalogTabularSection.Products.Barcodes\");",
            "Q = \"SELECT CatalogTabularSection.Owner.Description FROM Catalog.Products AS CatalogTabularSection\";\n\
             T = Type(\"CatalogTabularSection.Products.Barcodes\");",
            "T = Type(\"CatalogTabularSection.Products.Barcodes\");\n\
             Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";",
            // Последняя инструкция процедуры и инструкция в ветке `Иначе` - без `;`.
            "Procedure A()\n\
             \tQ = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\"\n\
             EndProcedure\n\
             &AtServer\n\
             Procedure B()\n\
             \tT = Type(\"CatalogTabularSection.Products.Barcodes\")\n\
             EndProcedure",
            "If F Then\n\
             \tQ = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\"\n\
             Else\n\
             \tT = Type(\"CatalogTabularSection.Products.Barcodes\")\n\
             EndIf;",
            "If Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\" Then\n\
             \tT = Type(\"CatalogTabularSection.Products.Barcodes\")\n\
             EndIf;",
            "If F Then Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\" \
             Else T = Type(\"CatalogTabularSection.Products.Barcodes\") EndIf;",
            "For Each R In Find(\"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\") Do\n\
             \tT = Type(\"CatalogTabularSection.Products.Barcodes\")\n\
             EndDo;",
            "Function A(Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\") Export\n\
             \tReturn Type(\"CatalogTabularSection.Products.Barcodes\");\n\
             EndFunction",
            "Function F(\n\
             \tQ = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\") Export\n\
             \tReturn Type(\"CatalogTabularSection.Products.Barcodes\");\n\
             EndFunction",
            "#If Server Then\n\
             Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             #Else\n\
             // Client: no query\n\
             #EndIf\n\
             T = Type(\"CatalogTabularSection.Products.Barcodes\");",
            "X = 1;\n\
             #If Server Then\n\
             Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             #Else\n\
             T = Type(\"CatalogTabularSection.Products.Barcodes\");\n\
             #EndIf",
            "X = 1;\n\
             ~M:\n\
             #If Server Then\n\
             Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             #Else\n\
             T = Type(\"CatalogTabularSection.Products.Barcodes\");\n\
             #EndIf",
            "Procedure P() Export\n\
             #If Server Then\n\
             \tQ = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             #Else\n\
             \tT = Type(\"CatalogTabularSection.Products.Barcodes\");\n\
             #EndIf\n\
             EndProcedure",
            // Запрос и тип - аргументы одного вызова.
            "Process(\"SELECT CatalogTabularSection.Owner.Description FROM Catalog.Products AS CatalogTabularSection\", \
             Type(\"CatalogTabularSection.Products.Barcodes\"));",
            // Запрос и тип - в разных ветках одного присваивания.
            "Result =\n\
             #If Server Then\n\
             \tQuery(\"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\");\n\
             #Else\n\
             \tType(\"CatalogTabularSection.Products.Barcodes\");\n\
             #EndIf",
            // Тип в списке типов, в том числе с квалификаторами.
            "D = New TypeDescription(\"String, CatalogTabularSection.Products.Barcodes\");\n\
             Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";",
            "D = New TypeDescription(\"CatalogTabularSection.Products.Barcodes\", , Qualifiers);\n\
             Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";",
            "Процедура А()\n\
             \tЗ = \"ВЫБРАТЬ 1 ИЗ Справочник.Products КАК CatalogTabularSection\"\n\
             КонецПроцедуры\n\
             Процедура Б()\n\
             \tТ = Тип(\"CatalogTabularSection.Products.Barcodes\")\n\
             КонецПроцедуры",
            // Вызов конструктора типа, перенесённый на несколько строк.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             T = Type(\n\
             \t\"CatalogTabularSection.Products.Barcodes\");",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             T = Type(\"CatalogTabularSection.Products.Barcodes\"\n\
             );",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             T = Type\n\
             (\n\
             \"CatalogTabularSection.Products.Barcodes\" // name\n\
             );",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             T = Type( // name\n\
             \"CatalogTabularSection.Products.Barcodes\");",
            "З = \"ВЫБРАТЬ 1 ИЗ Справочник.Products КАК CatalogTabularSection\";\n\
             Т = Тип(\n\
             \"CatalogTabularSection.Products.Barcodes\"\n\
             );",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             D = New TypeDescription(\n\
             \t\"CatalogTabularSection.Products.Barcodes\",\n\
             \t,\n\
             \tQualifiers);",
            "З = \"ВЫБРАТЬ 1 ИЗ Справочник.Products КАК СправочникТабличнаяЧасть\";\n\
             Т = Тип(\n\
             \"СправочникТабличнаяЧасть.Products.Barcodes\");",
            // Аргумент в ветках препроцессора: имя типа - литерал каждой ветки.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             T = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Products.Barcodes\"\n\
             #Else\n\
             \"Number\"\n\
             #EndIf\n\
             );",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             T = Type(\n\
             #If Server Then\n\
             \"Number\"\n\
             #Else\n\
             \"CatalogTabularSection.Products.Barcodes\"\n\
             #EndIf\n\
             );",
            "Suffix = \"\";\n\
             Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             T = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Products.Barcodes\"\n\
             #Else\n\
             \"Number\" + Suffix\n\
             #EndIf\n\
             );",
            // Добавляемые и вычитаемые типы `TypeDescription`.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             D = New TypeDescription(Base, \"CatalogTabularSection.Products.Barcodes\");",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             D = New TypeDescription(Base, , \"CatalogTabularSection.Products.Barcodes\");",
            // `Factory.` в удалённом коде к вызову не относится.
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             T =\n\
             #Delete\n\
             Factory.\n\
             #EndDelete\n\
             Type(\"CatalogTabularSection.Products.Barcodes\");",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             T = Type(\n\
             #If Server Then\n\
             \"CatalogTabularSection.Products.Barcodes\"\n\
             #ElsIf Client Then\n\
             \"Number\"\n\
             #Else\n\
             Name\n\
             #EndIf\n\
             );",
            "Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             T = Type(\n\
             #Delete\n\
             \"Number\" + \"\" +\n\
             #EndDelete\n\
             \"CatalogTabularSection.Products.Barcodes\");",
            // Удалённое сцепление к аргументу не относится.
            "Suffix = \"\";\n\
             Q = \"SELECT 1 FROM Catalog.Products AS CatalogTabularSection\";\n\
             T = Type(\"CatalogTabularSection.Products.Barcodes\"\n\
             #Delete\n\
             + Suffix\n\
             #EndDelete\n\
             );",
            // Многострочный литерал перед вызовом не сдвигает номер литерала.
            "Q = \"SELECT 1\n\
             |FROM Catalog.Products AS CatalogTabularSection\";\n\
             T = Type(\n\
             \"CatalogTabularSection.Products.Barcodes\");",
        ] {
            let refs: Vec<_> = kinds(src)
                .into_iter()
                .filter(|(_, _, kind)| *kind == "ref_type")
                .collect();
            assert_eq!(refs, ty, "{src}");
        }
    }

    /// Псевдоним объявляют только литералы: комментарий поле не скрывает. Поле
    /// с именем, похожим на тип табличной части, но без ссылки по нему, не
    /// снимает соседние строки при отсечении псевдонимов.
    #[test]
    fn query_alias_declared_only_in_literals() {
        assert_eq!(
            kinds(
                "// FROM Catalog.Products AS CatalogTabularSection\n\
                 Q = \"SELECT CatalogTabularSection.Owner.Description FROM \" + T;"
            ),
            vec![("Catalog.Owner".to_string(), None, "ref_type")]
        );
        let src = "Q = \"ВЫБРАТЬ МояТабличнаяЧасть.Поле.Под, Справочник.Товары.Состав.Ссылка \
                   ИЗ Справочник.Товары.Состав КАК МояТабличнаяЧасть\";";
        let found = kinds(src);
        assert_eq!(
            found.iter().filter(|(_, _, kind)| *kind == "query").count(),
            2,
            "{found:?}"
        );
    }

    /// Английские суффиксы `RecordManager`, `ValueManager`, `TabularSection[Row]`
    /// дают ссылку только у видов, где есть русская пара.
    #[test]
    fn en_partial_ref_suffixes_only_for_supported_kinds() {
        for src in [
            "T = Type(\"DocumentRecordManager.Order\");",
            "T = Type(\"EnumValueManager.Color\");",
            "T = Type(\"AccumulationRegisterTabularSection.Sales.Rows\");",
        ] {
            assert!(
                kinds(src).iter().all(|(_, _, kind)| *kind != "ref_type"),
                "{src}: {:?}",
                kinds(src)
            );
        }
        assert_eq!(
            kinds("T = Type(\"InformationRegisterRecordManager.Prices\");"),
            vec![("InformationRegister.Prices".to_string(), None, "ref_type")]
        );
        for f in META_FORMS {
            for (ru_suf, en_suf) in EN_REF_SUFFIXES_BY_RU {
                let supported = f
                    .reftypes
                    .contains(&format!("{}{}", f.ru_singular, ru_suf).as_str());
                let src = format!("T = Type(\"{}{}.Item.Part\");", f.en_singular, en_suf);
                let expected = if supported {
                    vec![(format!("{}.Item", f.canonical), None, "ref_type")]
                } else {
                    Vec::new()
                };
                assert_eq!(kinds(&src), expected, "{src}");
            }
        }
    }

    #[test]
    fn ref_type_en_in_string() {
        let r = kinds("Т = Тип(\"DocumentRef.Заказ\");");
        assert_eq!(r, vec![("Document.Заказ".to_string(), None, "ref_type")]);
    }

    #[test]
    fn query_path_with_tabular() {
        // Путь метаданных в тексте запроса: 3-й сегмент = имя ТЧ.
        let r =
            kinds("Запрос.Текст = \"ВЫБРАТЬ Ссылка ИЗ Документ.РеализацияТоваровУслуг.Товары\";");
        assert_eq!(
            r,
            vec![(
                "Document.РеализацияТоваровУслуг".to_string(),
                Some("Товары".to_string()),
                "query"
            )]
        );
    }

    #[test]
    fn query_path_head_only() {
        let r = kinds("Текст = \"ИЗ Справочник.Номенклатура КАК Н\";");
        assert_eq!(r, vec![("Catalog.Номенклатура".to_string(), None, "query")]);
    }

    #[test]
    fn escaped_quote_keeps_string_intact() {
        // "" — экранированная кавычка, строка не закрывается раньше времени.
        let r = kinds("А = \"x\"\"y\"; Док = Документы.Заказ.Создать();");
        assert_eq!(r, vec![("Document.Заказ".to_string(), None, "manager")]);
    }

    #[test]
    fn multiline_string_literal() {
        // Многострочный литерал запроса: путь на 2-й физической строке.
        let src = "Запрос.Текст =\n\"ВЫБРАТЬ * ИЗ Документ.Заказ\nГДЕ Истина\";";
        let r = extract_code_usages(src);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].object_ref, "Document.Заказ");
        assert_eq!(r[0].usage_kind, "query");
        assert_eq!(r[0].line, 2, "путь на 2-й физической строке литерала");
    }

    /// Обращения вида `(объект, вид, строка)` — для проверок по строкам модуля.
    fn located(src: &str) -> Vec<(String, &'static str, usize)> {
        extract_code_usages(src)
            .into_iter()
            .map(|u| (u.object_ref, u.usage_kind, u.line))
            .collect()
    }

    #[test]
    fn comments_in_query_text_are_not_usages() {
        // Текст запроса схемы компоновки: комментарий никто не вырезал заранее.
        let refs = |q: &str| -> Vec<(String, usize)> {
            extract_query_usages(q)
                .into_iter()
                .map(|u| (u.object_ref, u.line))
                .collect()
        };
        assert_eq!(
            refs(
                "ВЫБРАТЬ Т.Ссылка // ИЗ Документ.Акт\n// СОЕДИНЕНИЕ Справочник.Скидки \"\nИЗ Документ.Заказ КАК Т\n\t//Справочник.Цены"
            ),
            vec![("Document.Заказ".to_string(), 3)]
        );
        // `//` внутри строковой константы запроса комментария не начинает.
        assert_eq!(
            refs("ВЫБРАТЬ \"http://x\", ЗНАЧЕНИЕ(Справочник.Цены.Опт) ИЗ Документ.Заказ // Документ.Акт"),
            vec![
                ("Catalog.Цены".to_string(), 1),
                ("Document.Заказ".to_string(), 1)
            ]
        );
    }

    #[test]
    fn commented_query_lines_are_not_usages() {
        // #142: соединение закомментировано в тексте запроса и в самом модуле.
        for commented in [
            "\t|\t// СОЕДИНЕНИЕ Справочник.Скидки КАК С",
            "//\t|\tСОЕДИНЕНИЕ Справочник.Скидки КАК С",
            "\t// |\tСОЕДИНЕНИЕ Справочник.Скидки КАК С",
        ] {
            let src = format!(
                "Т =\n\"ВЫБРАТЬ * ИЗ Справочник.Товары КАК Т\n{commented}\n\t|\tСОЕДИНЕНИЕ Справочник.Цены КАК Ц\";"
            );
            assert_eq!(
                located(&src),
                vec![
                    ("Catalog.Товары".to_string(), "query", 2),
                    ("Catalog.Цены".to_string(), "query", 4),
                ],
                "{commented}"
            );
        }
    }

    #[test]
    fn query_before_trailing_comment_is_kept() {
        let src = "Т =\n\"ВЫБРАТЬ *\n|ИЗ Справочник.Товары КАК Т // вместо Справочник.Скидки\n|\";";
        assert_eq!(
            located(src),
            vec![("Catalog.Товары".to_string(), "query", 3)]
        );
    }

    #[test]
    fn quotes_in_commented_module_line_do_not_close_the_literal() {
        // Кавычка закомментированной строки не закрывает литерал: иначе строка 4
        // читалась бы как код, а код после литерала — как его текст.
        let src = "Т =\n\"ВЫБРАТЬ * ИЗ Справочник.Товары КАК Т\n//|ГДЕ Т.Код = \"\n\
                   |СОЕДИНЕНИЕ Справочник.Цены КАК Ц\";\nД = Документы.Заказ.Создать();";
        assert_eq!(
            located(src),
            vec![
                ("Catalog.Товары".to_string(), "query", 2),
                ("Catalog.Цены".to_string(), "query", 4),
                ("Document.Заказ".to_string(), "manager", 5),
            ]
        );
    }

    #[test]
    fn query_comment_does_not_hide_the_closing_quote() {
        // `//` в тексте запроса — комментарий запроса, а не модуля.
        let src = "Т =\n\"ВЫБРАТЬ 1\n|// ИЗ Справочник.Скидки\"; Д = Документы.Заказ.Создать();";
        assert_eq!(
            located(src),
            vec![("Document.Заказ".to_string(), "manager", 3)]
        );
    }

    #[test]
    fn slashes_in_query_constant_are_not_a_comment() {
        let src = "Т =\n\"ВЫБРАТЬ\n|\"\"http://a\"\" КАК Адрес ИЗ Справочник.Товары КАК Т\";";
        assert_eq!(
            located(src),
            vec![("Catalog.Товары".to_string(), "query", 3)]
        );
    }

    #[test]
    fn unknown_collection_skipped() {
        // Не-метаданная коллекция (СписокЗаказов) и примитивы не дают рёбер.
        assert!(kinds("Список.Количество();").is_empty());
        assert!(kinds("Х = 1.5;").is_empty());
    }

    #[test]
    fn object_ref_accepts_plural_type_forms() {
        // Папка выгрузки и менеджер коллекции — множественное число; в индексе
        // связей, обращений и прав тип хранится в единственном.
        for (input, expected) in [
            ("Documents.ЗаказКлиента", "Document.ЗаказКлиента"),
            ("Документы.ЗаказКлиента", "Document.ЗаказКлиента"),
            ("documents.ЗаказКлиента", "Document.ЗаказКлиента"),
            ("РегистрыСведений.Цены", "InformationRegister.Цены"),
            (
                "ChartsOfAccounts.Хозрасчетный",
                "ChartOfAccounts.Хозрасчетный",
            ),
            // Типы без менеджера коллекции — по папке выгрузки.
            (
                "CommonModules.ОбщегоНазначения",
                "CommonModule.ОбщегоНазначения",
            ),
            ("Roles.ПолныеПрава", "Role.ПолныеПрава"),
            // Единственное число и незнакомый тип остаются как были.
            ("Документ.ЗаказКлиента", "Document.ЗаказКлиента"),
            ("Document.ЗаказКлиента", "Document.ЗаказКлиента"),
            (
                "CommonModule.ОбщегоНазначения",
                "CommonModule.ОбщегоНазначения",
            ),
            ("Заказы.ЗаказКлиента", "Заказы.ЗаказКлиента"),
            // Вложенные подсистема и макет — тоже виды, а табличная часть — имя.
            (
                "Подсистема.Продажи.Подсистема.Опт",
                "Subsystem.Продажи.Subsystem.Опт",
            ),
            ("Отчет.Остатки.Макет.Схема", "Report.Остатки.Template.Схема"),
            ("Документ.План.Задачи", "Document.План.Задачи"),
            ("Документ.План.Задачи.Срок", "Document.План.Задачи.Срок"),
            ("Документ.План.Макет", "Document.План.Макет"),
            ("ОбщийМодуль", "ОбщийМодуль"),
        ] {
            assert_eq!(normalize_object_ref(input), expected, "{input}");
        }
    }

    #[test]
    fn sql_literal_equal_to_object_ref_gets_english_type() {
        for (sql, expected, from, to) in [
            (
                "SELECT 1 FROM metadata_code_usages WHERE object_ref = 'Документ.ЗаказКлиента'",
                "SELECT 1 FROM metadata_code_usages WHERE object_ref = 'Document.ЗаказКлиента'",
                "'Документ.ЗаказКлиента'",
                "'Document.ЗаказКлиента'",
            ),
            // Формы и модули хранят папку выгрузки — множественное число.
            (
                "SELECT 1 FROM metadata_forms WHERE owner_full_name='Документы.ЗаказКлиента'",
                "SELECT 1 FROM metadata_forms WHERE owner_full_name='Documents.ЗаказКлиента'",
                "'Документы.ЗаказКлиента'",
                "'Documents.ЗаказКлиента'",
            ),
            // Шаблон LIKE по ссылке целиком — тоже ссылка на объект.
            (
                "SELECT 1 FROM data_links WHERE to_object LIKE 'Справочник.Заказ%'",
                "SELECT 1 FROM data_links WHERE to_object LIKE 'Catalog.Заказ%'",
                "'Справочник.Заказ%'",
                "'Catalog.Заказ%'",
            ),
            // Двойные кавычки SQLite читает как строку, если такого имени нет.
            (
                "SELECT 1 FROM data_links WHERE to_object = \"РегистрСведений.Цены\"",
                "SELECT 1 FROM data_links WHERE to_object = \"InformationRegister.Цены\"",
                "\"РегистрСведений.Цены\"",
                "\"InformationRegister.Цены\"",
            ),
        ] {
            let (normalized, replaced) = normalize_sql_object_refs(sql);
            assert_eq!(normalized, expected);
            assert_eq!(replaced, vec![(from.to_string(), to.to_string())]);
        }
    }

    #[test]
    fn sql_literal_with_other_text_is_left_as_written() {
        for sql in [
            // Русский тип в коде модуля: замена внутри шаблона обнуляла поиск.
            "SELECT count(*) FROM functions WHERE body LIKE '%ОткрытьФорму(\"Документ.%'",
            "SELECT count(*) FROM functions WHERE body LIKE '%= \"Справочник.%'",
            "SELECT count(*) FROM functions WHERE body LIKE \"%Тип('Документ.%\"",
            // Экранированная кавычка внутри литерала литерал не закрывает.
            "SELECT count(*) FROM functions WHERE body LIKE '%''Документ.%'",
            // Комментарии и имена в скобках и обратных кавычках — не литералы.
            "SELECT 1 -- 'Документ.ЗаказКлиента'\nFROM files",
            "SELECT 1 /* 'Документ.ЗаказКлиента' */ FROM files",
            "SELECT 1 AS ['Документ.X'], 2 AS `'Документ.X'` FROM files",
            // Незнакомый тип и английский тип.
            "SELECT 1 FROM data_links WHERE to_object = 'Заказ.Клиента'",
            "SELECT 1 FROM data_links WHERE to_object = 'Document.ЗаказКлиента'",
            // Незакрытый литерал — запрос уйдёт в SQLite как есть и вернёт ошибку.
            "SELECT 1 FROM data_links WHERE to_object = 'Документ.ЗаказКлиента",
        ] {
            let (normalized, replaced) = normalize_sql_object_refs(sql);
            assert_eq!(normalized, sql);
            assert!(replaced.is_empty(), "{sql}: {replaced:?}");
        }
    }

    #[test]
    fn sql_normalization_touches_only_prefixes_of_quoted_tokens() {
        // В одном запросе: ссылка на объект заменяется, шаблон по коду — нет.
        let (normalized, replaced) = normalize_sql_object_refs(
            "SELECT 1 FROM metadata_code_usages u JOIN functions f ON f.id = u.id \
             WHERE u.object_ref IN ('Документ.Заказ', 'Справочник.Валюты') \
             AND f.body LIKE '%\"Документ.Заказ\"%'",
        );
        assert_eq!(
            normalized,
            "SELECT 1 FROM metadata_code_usages u JOIN functions f ON f.id = u.id \
             WHERE u.object_ref IN ('Document.Заказ', 'Catalog.Валюты') \
             AND f.body LIKE '%\"Документ.Заказ\"%'"
        );
        assert_eq!(replaced.len(), 2);
    }

    #[test]
    fn sql_normalization_preserves_compound_suffixes_and_prefix_literals() {
        for (from, to) in [
            ("'Отчет.X.Template.Y'", "'Report.X.Template.Y'"),
            ("'Справочник.Организации.%'", "'Catalog.Организации.%'"),
            ("'Документ.'", "'Document.'"),
        ] {
            let (query, replaced) = normalize_sql_object_refs(&format!("SELECT {from} || ''"));
            assert_eq!(query, format!("SELECT {to} || ''"));
            assert_eq!(replaced, vec![(from.to_owned(), to.to_owned())]);
        }
    }

    #[test]
    fn register_irregular_plural() {
        let r = kinds("РегистрыСведений.КурсыВалют.СоздатьНаборЗаписей();");
        assert_eq!(
            r,
            vec![(
                "InformationRegister.КурсыВалют".to_string(),
                None,
                "manager"
            )]
        );
    }

    #[test]
    fn query_usages_keep_virtual_tables_out_of_member_path() {
        // Регистр бухгалтерии: третий сегмент `Остатки` — виртуальная таблица
        // платформы, а не табличная часть, поэтому член объекта не пишется.
        let r = qkinds("ИЗ РегистрБухгалтерии.Хозрасчетный.Остатки КАК Остатки");
        assert_eq!(
            r,
            vec![("AccountingRegister.Хозрасчетный".to_string(), None, "query")]
        );
        // Английское написание виртуальной таблицы — тоже не член объекта.
        let r = extract_query_usages("ИЗ AccountingRegister.Хозрасчетный.Balance КАК Остатки");
        assert_eq!(r[0].object_ref, "AccountingRegister.Хозрасчетный");
        assert_eq!(r[0].member_path, None);

        // Справочник без третьего сегмента.
        let r = qkinds("ВЫБРАТЬ Ссылка ИЗ Справочник.Контрагенты");
        assert_eq!(r, vec![("Catalog.Контрагенты".to_string(), None, "query")]);

        // Документ с табличной частью: третий сегмент — член объекта.
        let r = qkinds("ВЫБРАТЬ Номенклатура ИЗ Документ.РеализацияТоваров.Товары");
        assert_eq!(
            r,
            vec![(
                "Document.РеализацияТоваров".to_string(),
                Some("Товары".to_string()),
                "query"
            )]
        );

        // Номер строки — физический, по переводам строк текста запроса.
        let r = extract_query_usages("ВЫБРАТЬ\nСсылка\nИЗ Справочник.Организации");
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].line, 3);
        assert_eq!(r[0].usage_kind, "query");
    }

    /// #127: запрос, оборванный на точке после имени, не паникует (лексемы
    /// за концом массива нет) и даёт то, что успело собраться до точки.
    #[test]
    fn query_paths_cut_at_trailing_dot_do_not_panic() {
        // Двухсегментное имя без второго сегмента: пути нет.
        assert!(qkinds("ВЫБРАТЬ * ИЗ Справочник.").is_empty());
        // Двухсегментное имя с точкой в конце: полный путь из двух сегментов.
        assert_eq!(
            qkinds("ВЫБРАТЬ * ИЗ Справочник.Номенклатура."),
            vec![("Catalog.Номенклатура".to_string(), None, "query")]
        );
        // Трёхсегментное и оборванное четвёртым сегментом.
        let member = vec![(
            "Document.Заказ".to_string(),
            Some("Товары".to_string()),
            "query",
        )];
        assert_eq!(qkinds("ВЫБРАТЬ * ИЗ Документ.Заказ.Товары."), member);
        assert_eq!(
            qkinds("ВЫБРАТЬ * ИЗ Документ.Заказ.Товары.Номенклатура."),
            member
        );
        // Контроль: после обычной точки код продолжается — ссылки прежние.
        assert_eq!(
            qkinds("ВЫБРАТЬ * ИЗ Документ.Заказ.Товары КАК Т ГДЕ Т.Ссылка = &Ссылка"),
            member
        );
        assert_eq!(
            qkinds("ВЫБРАТЬ * ИЗ Справочник.Номенклатура. КАК Т"),
            vec![("Catalog.Номенклатура".to_string(), None, "query")]
        );
        // Оборванное имя в комментарии и в литерале.
        assert_eq!(
            qkinds("ВЫБРАТЬ * ИЗ Справочник.Номенклатура // Документ.Заказ.\n"),
            vec![("Catalog.Номенклатура".to_string(), None, "query")]
        );
        assert_eq!(
            qkinds("ВЫБРАТЬ \"Документ.\" ИЗ Справочник.Номенклатура"),
            vec![("Catalog.Номенклатура".to_string(), None, "query")]
        );
    }

    /// #127: поле псевдонима таблицы (`Документ.Дата` при `КАК Документ`) —
    /// не объект `Document.Дата`; источник `Документ.Invoice` сохраняется,
    /// в том числе когда псевдоним объявлен после использования.
    #[test]
    fn query_alias_fields_are_not_objects() {
        let q = "ВЫБРАТЬ\n\tДокумент.Дата КАК Дата,\n\tДокумент.Ссылка.Номер\nИЗ\n\tДокумент.Invoice КАК Документ";
        assert_eq!(
            qkinds(q),
            vec![("Document.Invoice".to_string(), None, "query")]
        );
        // Английское написание и Unicode-имя псевдонима в другом регистре.
        let q = "SELECT Document.Date FROM Document.Invoice AS document";
        assert_eq!(
            qkinds(q),
            vec![("Document.Invoice".to_string(), None, "query")]
        );
        let q = "ВЫБРАТЬ ДОКУМЕНТ.Дата ИЗ Документ.Счет КАК документ";
        assert_eq!(
            qkinds(q),
            vec![("Document.Счет".to_string(), None, "query")]
        );
        // Тип после ССЫЛКА, в ВЫРАЗИТЬ и ЗНАЧЕНИЕ остаётся объектом.
        let q = "ВЫБРАТЬ ВЫРАЗИТЬ(Документ.Основание КАК Документ.Заказ) КАК Основание \
                 ИЗ Документ.Встреча.Участники КАК Документ \
                 ГДЕ Документ.Контакт ССЫЛКА Справочник.Партнеры \
                 И Документ.Вид = ЗНАЧЕНИЕ(Перечисление.Виды.Первый)";
        assert_eq!(
            qkinds(q),
            vec![
                ("Document.Заказ".to_string(), None, "query"),
                (
                    "Document.Встреча".to_string(),
                    Some("Участники".to_string()),
                    "query"
                ),
                ("Catalog.Партнеры".to_string(), None, "query"),
                ("Enum.Виды".to_string(), Some("Первый".to_string()), "query"),
            ]
        );
        // Запятая в перечне таблиц открывает источник.
        let q = "ВЫБРАТЬ 1 ИЗ Справочник.А КАК Справочник, Справочник.Б КАК Б";
        assert_eq!(
            qkinds(q),
            vec![
                ("Catalog.А".to_string(), None, "query"),
                ("Catalog.Б".to_string(), None, "query"),
            ]
        );
    }

    /// Области видимости: псевдоним подзапроса не виден снаружи, псевдоним
    /// внешнего запроса виден в подзапросе; пакет и части объединения —
    /// отдельные области.
    #[test]
    fn query_alias_scopes() {
        // Внутри подзапроса `Документ` — псевдоним, снаружи `Вложенный`.
        let q = "ВЫБРАТЬ Вложенный.Дата ИЗ (ВЫБРАТЬ Документ.Дата КАК Дата \
                 ИЗ Документ.Invoice КАК Документ) КАК Вложенный";
        assert_eq!(
            qkinds(q),
            vec![("Document.Invoice".to_string(), None, "query")]
        );
        // Псевдоним внешнего запроса виден в коррелированном подзапросе.
        let q = "ВЫБРАТЬ 1 ИЗ Документ.Заказ КАК Документ ГДЕ Документ.Ссылка В \
                 (ВЫБРАТЬ Т.Ссылка ИЗ Документ.Счет КАК Т ГДЕ Т.Основание = Документ.Ссылка)";
        assert_eq!(
            qkinds(q),
            vec![
                ("Document.Заказ".to_string(), None, "query"),
                ("Document.Счет".to_string(), None, "query"),
            ]
        );
        // Псевдоним первого запроса пакета во втором не действует.
        let q = "ВЫБРАТЬ 1 ИЗ Документ.Заказ КАК Документ;\nВЫБРАТЬ Документ.Счет.Номер";
        assert_eq!(
            qkinds(q),
            vec![
                ("Document.Заказ".to_string(), None, "query"),
                (
                    "Document.Счет".to_string(),
                    Some("Номер".to_string()),
                    "query"
                ),
            ]
        );
        // Каждая часть объединения — своя область; источники обеих частей целы.
        let q = "ВЫБРАТЬ Документ.Дата ИЗ Документ.Встреча КАК Документ \
                 ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Документ.Дата ИЗ Документ.Звонок КАК Документ";
        assert_eq!(
            qkinds(q),
            vec![
                ("Document.Встреча".to_string(), None, "query"),
                ("Document.Звонок".to_string(), None, "query"),
            ]
        );
    }

    /// Регистр и его виртуальная таблица с параметрами: источник цел, путь
    /// внутри параметров виртуальной таблицы — поле псевдонима.
    #[test]
    fn query_alias_keeps_register_virtual_table() {
        let q = "ВЫБРАТЬ РегистрСведений.Цена ИЗ \
                 РегистрСведений.Цены.СрезПоследних(&Дата, Вид = &Вид) КАК РегистрСведений \
                 ЛЕВОЕ СОЕДИНЕНИЕ РегистрНакопления.Остатки.Остатки(, Склад В (ВЫБРАТЬ 1)) КАК О \
                 ПО О.Номенклатура = РегистрСведений.Номенклатура";
        assert_eq!(
            qkinds(q),
            vec![
                ("InformationRegister.Цены".to_string(), None, "query"),
                ("AccumulationRegister.Остатки".to_string(), None, "query"),
            ]
        );
        // Параметр — не источник, таблица из комментария не читается.
        let q = "ВЫБРАТЬ &Документ.Дата // ИЗ Справочник.Старый\nИЗ Справочник.Новый КАК Документ";
        assert_eq!(
            qkinds(q),
            vec![("Catalog.Новый".to_string(), None, "query")]
        );
    }

    // ── template_call / common_template_call (Требование 2 ТЗ, C2) ──────────

    #[test]
    fn template_call_from_literal() {
        let r = extract_extra_usages("Схема = ПолучитьМакет(\"ПФ_MXL_Вакансия\");", None);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].object_ref, "Template");
        assert_eq!(r[0].object_ref_key, "template");
        assert_eq!(r[0].member_path.as_deref(), Some("ПФ_MXL_Вакансия"));
        assert_eq!(r[0].usage_kind, "template_call");
        assert_eq!(r[0].line, 1);
    }

    #[test]
    fn common_template_call_from_literal() {
        let r = extract_extra_usages("Макет = ПолучитьОбщийМакет(\"ОбщаяПечатнаяФорма\");", None);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].object_ref, "CommonTemplate.ОбщаяПечатнаяФорма");
        assert_eq!(r[0].object_ref_key, "commontemplate.общаяпечатнаяформа");
        assert_eq!(r[0].member_path.as_deref(), Some("ОбщаяПечатнаяФорма"));
        assert_eq!(r[0].usage_kind, "common_template_call");
    }

    #[test]
    fn template_calls_accept_case_space_and_both_kinds_on_one_line() {
        let r = extract_extra_usages(
            "А = получитьмакет ( \"Первый\" ); Б = ПолучитьОбщийМакет(\"Второй\");",
            None,
        );
        let got: Vec<(&str, Option<&str>)> = r
            .iter()
            .map(|u| (u.usage_kind, u.member_path.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("template_call", Some("Первый")),
                ("common_template_call", Some("Второй")),
            ]
        );
    }

    #[test]
    fn template_calls_ignored_outside_real_code_or_without_single_literal() {
        // Комментарий.
        assert!(extra_kinds("// ПолучитьМакет(\"X\")").is_empty());
        // Внутри строкового литерала — это текст, а не вызов.
        assert!(extract_extra_usages("С = \"ПолучитьМакет(\"\"X\"\")\";", None).is_empty());
        // Аргумент — не один литерал: переменная, склейка, второй аргумент.
        assert!(extra_kinds("ПолучитьМакет(Имя)").is_empty());
        assert!(extra_kinds("ПолучитьМакет(\"X\" + Суффикс)").is_empty());
        assert!(extra_kinds("ПолучитьМакет(\"X\", Параметр)").is_empty());
        // Не наш вызов, лишь похожее имя.
        assert!(extra_kinds("МойПолучитьМакет(\"X\")").is_empty());
        // Пустой литерал и имя с пробелом — не идентификатор макета.
        assert!(extra_kinds("ПолучитьМакет(\"\")").is_empty());
        assert!(extra_kinds("ПолучитьМакет(\"Два слова\")").is_empty());
    }

    /// Метод-форма с менеджер-приёмником: владелец известен сразу (A1).
    #[test]
    fn template_call_via_manager_resolves_owner_from_receiver() {
        let r = extract_extra_usages("Схема = Справочники.Вакансии.ПолучитьМакет(\"ПФ\");", None);
        // Строка даёт и `manager` (Справочники.Вакансии), и сам вызов макета.
        let tpl: Vec<&CodeUsage> = r
            .iter()
            .filter(|u| u.usage_kind.starts_with("template"))
            .collect();
        assert_eq!(tpl.len(), 1, "{r:?}");
        assert_eq!(tpl[0].usage_kind, "template_call_via_manager");
        assert_eq!(tpl[0].object_ref, "Catalog.Вакансии");
        assert_eq!(tpl[0].object_ref_key, "catalog.вакансии");
        assert_eq!(tpl[0].member_path.as_deref(), Some("ПФ"));

        // EN-коллекция в одну папку выгрузки.
        let r = extract_extra_usages("Схема = Catalogs.Вакансии.ПолучитьМакет(\"ПФ\");", None);
        let tpl = r
            .iter()
            .find(|u| u.usage_kind.starts_with("template"))
            .expect("метод-форма извлечена");
        assert_eq!(tpl.object_ref, "Catalog.Вакансии");
        assert_eq!(tpl.usage_kind, "template_call_via_manager");
    }

    /// Метод-форма с нераспознанным приёмником — непокрытая форма (A1/A2).
    #[test]
    fn template_call_via_receiver_is_counted_not_resolved() {
        let r = extract_extra_usages("Схема = ОбъектПеременная.ПолучитьМакет(\"Y\");", None);
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].usage_kind, "template_call_via_receiver");
        assert_eq!(r[0].object_ref, "Template");
        assert_eq!(r[0].object_ref_key, "template");
        assert_eq!(r[0].member_path.as_deref(), Some("Y"));
    }

    /// `Метаданные.Справочники.X` — не вызов макета и не менеджер-приёмник.
    #[test]
    fn metadata_prefix_does_not_confuse_manager_receiver() {
        // Обращение к метаданным без вызова макета: template-строк нет вовсе.
        let r = extract_extra_usages(
            "Если Метаданные.Справочники.Вакансии.Существует() Тогда",
            None,
        );
        assert!(
            r.iter().all(|u| !u.usage_kind.starts_with("template")),
            "Метаданные.Справочники.X не должен давать вызов макета: {r:?}"
        );
        // Вызов через `Метаданные.Справочники.X`: первый идентификатор цепочки
        // `Метаданные` не менеджер → владелец НЕ приписывается (непокрытая форма).
        let r = extract_extra_usages(
            "С = Метаданные.Справочники.Вакансии.ПолучитьМакет(\"Y\");",
            None,
        );
        let tpl: Vec<&CodeUsage> = r
            .iter()
            .filter(|u| u.usage_kind.starts_with("template"))
            .collect();
        assert_eq!(tpl.len(), 1, "{r:?}");
        assert_eq!(tpl[0].usage_kind, "template_call_via_receiver");
    }

    #[test]
    fn template_call_marker_does_not_break_neighbour_usages() {
        // Маркер литерала не должен ломать соседние извлечения на той же строке.
        // Здесь нужен весь набор индексатора: `manager` даёт базовый разбор,
        // `template_call` — дополнительные каналы.
        let r = extract_code_usages_for_index(
            "Док = Документы.Заказ.СоздатьДокумент(); Схема = ПолучитьМакет(\"Макет1\");",
            None,
        );
        let kinds_got: Vec<&str> = r.iter().map(|u| u.usage_kind).collect();
        assert!(kinds_got.contains(&"manager"), "{r:?}");
        assert!(kinds_got.contains(&"template_call"), "{r:?}");
    }

    #[test]
    fn template_call_line_number_is_physical() {
        let src = "А = 1;\n\nБ = ПолучитьМакет(\"Макет\");";
        let r = extract_extra_usages(src, None);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].line, 3);
    }

    /// Выравнивание маркеров и `strings` на строке с продолжением
    /// многострочного литерала (маркер продолжения идёт в начале строки).
    #[test]
    fn template_call_after_multiline_string_matches_its_own_literal() {
        let src = "Текст = \"начало\nпродолжение\"; Схема = ПолучитьМакет(\"Цель\");";
        let r = extract_extra_usages(src, None);
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].usage_kind, "template_call");
        assert_eq!(r[0].member_path.as_deref(), Some("Цель"));
        assert_eq!(r[0].line, 2);
    }

    // ── резолв владельца макета при индексации ──────────────────────────────

    /// Английский вариант языка: `GetTemplate` / `GetCommonTemplate` и приёмники
    /// `ThisObject` / `Object` — те же каналы, что у русских форм.
    #[test]
    fn english_template_calls_use_the_same_channels() {
        let owner = Some("Document.SalesOrder");
        let r = extract_extra_usages("Template = GetTemplate(\"PF\");", owner);
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].object_ref, "Document.SalesOrder.Template.PF");
        assert_eq!(r[0].usage_kind, "template_call");

        let r = extract_extra_usages("Template = GetCommonTemplate(\"Invoice\");", owner);
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].object_ref, "CommonTemplate.Invoice");
        assert_eq!(r[0].usage_kind, "common_template_call");

        for src in [
            "Template = ThisObject.GetTemplate(\"PF\");",
            "Template = Object.gettemplate(\"PF\");",
        ] {
            let r = extract_extra_usages(src, owner);
            let tpl = r
                .iter()
                .find(|u| u.usage_kind.starts_with("template"))
                .unwrap_or_else(|| panic!("вызов макета не найден: {src}"));
            assert_eq!(tpl.object_ref, "Document.SalesOrder.Template.PF", "{src}");
            assert_eq!(tpl.usage_kind, "template_call", "{src}");
        }

        let r = extract_extra_usages("Template = Catalogs.Products.GetTemplate(\"Label\");", None);
        let tpl = r
            .iter()
            .find(|u| u.usage_kind == "template_call_via_manager")
            .unwrap_or_else(|| panic!("метод-форма через менеджер: {r:?}"));
        assert_eq!(tpl.object_ref, "Catalog.Products");
        assert_eq!(tpl.member_path.as_deref(), Some("Label"));
    }

    /// Владелец модуля известен: голая форма пишется РАЗРЕШЁННОЙ ссылкой —
    /// тогда её видят и рецепт `bsl_sql`, и `find_references`, и паспорт объекта.
    #[test]
    fn template_call_resolves_owner_from_module_path() {
        let r = extract_extra_usages("Схема = ПолучитьМакет(\"ПФ\");", Some("Catalog.Вакансии"));
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].object_ref, "Catalog.Вакансии.Template.ПФ");
        assert_eq!(r[0].object_ref_key, "catalog.вакансии.template.пф");
        assert_eq!(r[0].member_path.as_deref(), Some("ПФ"));
        assert_eq!(r[0].usage_kind, "template_call");
    }

    /// Приёмник-сам-объект (`ЭтотОбъект`, `Объект`): владелец макета — владелец модуля.
    #[test]
    fn template_call_resolves_self_receiver() {
        for src in [
            "Схема = ЭтотОбъект.ПолучитьМакет(\"ПФ\");",
            "Схема = Объект.ПолучитьМакет(\"ПФ\");",
        ] {
            let r = extract_extra_usages(src, Some("Document.Заказ"));
            let tpl = r
                .iter()
                .find(|u| u.usage_kind.starts_with("template"))
                .unwrap_or_else(|| panic!("вызов макета не найден: {src}"));
            assert_eq!(tpl.object_ref, "Document.Заказ.Template.ПФ", "{src}");
            assert_eq!(tpl.usage_kind, "template_call", "{src}");
        }
    }

    /// Без владельца модуля ссылка остаётся парой — резолв отдан потребителю.
    #[test]
    fn template_call_without_owner_stays_unresolved_pair() {
        let r = extract_extra_usages("Схема = ПолучитьМакет(\"ПФ\");", None);
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].object_ref, "Template");
        assert_eq!(r[0].object_ref_key, "template");
        assert_eq!(r[0].member_path.as_deref(), Some("ПФ"));
        assert_eq!(r[0].usage_kind, "template_call");
    }

    /// Общий макет разрешается всегда: имя уникально в конфигурации, владелец не
    /// нужен — даже у метод-формы с нераспознанным приёмником.
    #[test]
    fn common_template_call_is_always_resolved() {
        let r = extract_extra_usages(
            "М = Переменная.ПолучитьОбщийМакет(\"ОбщаяПечатнаяФорма\");",
            None,
        );
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].object_ref, "CommonTemplate.ОбщаяПечатнаяФорма");
        assert_eq!(r[0].usage_kind, "common_template_call");
    }

    /// Путь модуля → владелец: раскладка выгрузки, модули форм и расширения.
    #[test]
    fn owner_ref_from_path_covers_dump_layouts() {
        assert_eq!(
            owner_ref_from_path("base/Catalogs/Вакансии/Ext/ManagerModule.bsl").as_deref(),
            Some("Catalog.Вакансии")
        );
        assert_eq!(
            owner_ref_from_path("base/Catalogs/Вакансии/Forms/ФормаЭлемента/Ext/Form/Module.bsl")
                .as_deref(),
            Some("Catalog.Вакансии")
        );
        assert_eq!(
            owner_ref_from_path("extensions/Расш/Documents/Заказ/Ext/ObjectModule.bsl").as_deref(),
            Some("Document.Заказ")
        );
        assert_eq!(
            owner_ref_from_path("base/Reports/Отчёт/Ext/ObjectModule.bsl").as_deref(),
            Some("Report.Отчёт")
        );
        // Общий модуль макетов не имеет — владельца нет.
        assert_eq!(
            owner_ref_from_path("CommonModules/ОбщегоНазначения/Ext/Module.bsl"),
            None
        );
    }

    /// Нелитеральный аргумент `ПолучитьМакет(Выражение)`: цель неизвестна, но
    /// владелец известен — строка-маркер, по которой его макеты попадают в корзину
    /// вычисляемых ссылок, а не в приговор.
    #[test]
    fn template_call_non_literal_marks_owner() {
        let r = extract_extra_usages(
            "Макет = ПолучитьМакет(ИмяМакета);",
            Some("Report.РегламентированныйОтчёт"),
        );
        let m = r
            .iter()
            .find(|u| u.usage_kind == "template_call_non_literal")
            .unwrap_or_else(|| panic!("маркер не найден: {r:?}"));
        assert_eq!(m.object_ref, "Report.РегламентированныйОтчёт");
        assert_eq!(m.object_ref_key, "report.регламентированныйотчёт");
        assert!(m.member_path.is_none(), "имя макета неизвестно: {m:?}");

        // Без владельца приписать некому — маркера нет.
        assert!(
            extract_extra_usages("Макет = ПолучитьМакет(ИмяМакета);", None)
                .iter()
                .all(|u| u.usage_kind != "template_call_non_literal")
        );

        // Общий макет: корзина вычисляемых ссылок — про макеты владельца, тут его нет.
        assert!(
            extract_extra_usages("Макет = ПолучитьОбщийМакет(ИмяМакета);", Some("Report.X"))
                .is_empty()
        );

        // Менеджер-приёмник даёт владельца даже без пути модуля.
        let r = extract_extra_usages("Макет = Справочники.ВидыНалогов.ПолучитьМакет(Имя);", None);
        let m = r
            .iter()
            .find(|u| u.usage_kind == "template_call_non_literal")
            .unwrap_or_else(|| panic!("маркер не найден: {r:?}"));
        assert_eq!(m.object_ref, "Catalog.ВидыНалогов");
    }

    /// Склейка, второй аргумент и литерал не-идентификатор — та же неясная цель.
    #[test]
    fn template_call_non_literal_covers_concat_and_bad_literal() {
        for src in [
            "Макет = ПолучитьМакет(\"Форма\" + Номер);",
            "Макет = ПолучитьМакет(\"Форма\", Номер);",
            "Макет = ПолучитьМакет(\"Форма.СПодстановкой\");",
        ] {
            let r = extract_extra_usages(src, Some("Report.X"));
            assert!(
                r.iter()
                    .any(|u| u.usage_kind == "template_call_non_literal"),
                "{src}: {r:?}"
            );
        }
    }

    /// Приёмник-выражение (`ПолучитьМакетОбъекта(Ссылка).ПолучитьМакет("X")`):
    /// владельца из приёмника не вывести, но при известном пути модуля макет
    /// приписывается владельцу модуля — как делал канал 1.10.0. Вид сохраняется,
    /// чтобы число таких мест оставалось видно счётчиком.
    #[test]
    fn template_call_via_receiver_resolves_owner_when_known() {
        let src = "Схема = ОбщегоНазначения.ПолучитьМакетОбъекта(Ссылка).ПолучитьМакет(\"ПФ\");";
        let r = extract_extra_usages(src, Some("Report.РегламентированныйОтчёт"));
        let tpl = r
            .iter()
            .find(|u| u.usage_kind.starts_with("template"))
            .unwrap_or_else(|| panic!("вызов макета не найден: {r:?}"));
        assert_eq!(tpl.object_ref, "Report.РегламентированныйОтчёт.Template.ПФ");
        assert_eq!(tpl.usage_kind, "template_call_via_receiver");

        // Без владельца модуля та же строка остаётся парой-счётчиком.
        let r = extract_extra_usages(src, None);
        let tpl = r
            .iter()
            .find(|u| u.usage_kind.starts_with("template"))
            .unwrap_or_else(|| panic!("вызов макета не найден: {r:?}"));
        assert_eq!(tpl.object_ref, "Template");
        assert_eq!(tpl.usage_kind, "template_call_via_receiver");
    }

    // ── common_module_via_literal (F1b: строковый доступ к общему модулю) ─────

    #[test]
    fn common_module_literal_in_code_is_usage() {
        let r = extra_kinds("МодульСобытия = ОбщийМодуль(\"ОбменДаннымиСобытия\");");
        assert_eq!(
            r,
            vec![(
                "CommonModule.ОбменДаннымиСобытия".to_string(),
                None,
                "common_module_via_literal"
            )]
        );
    }

    #[test]
    fn common_module_literal_en_form_and_inner_spaces() {
        let r = extra_kinds("M = CommonModule( \"CommonModuleName\" );");
        assert_eq!(
            r,
            vec![(
                "CommonModule.CommonModuleName".to_string(),
                None,
                "common_module_via_literal"
            )]
        );
    }

    /// #192: аргумент и скобка на следующих строках. Номер строки — у литерала.
    #[test]
    fn common_module_call_split_between_lines() {
        let found = |code: &str| -> Vec<(String, &'static str, usize)> {
            extract_extra_usages(code, None)
                .into_iter()
                .map(|u| (u.object_ref, u.usage_kind, u.line))
                .collect()
        };
        let module = |line| {
            (
                "CommonModule.Цель".to_string(),
                "common_module_via_literal",
                line,
            )
        };
        for (code, line) in [
            ("М = ОбщегоНазначения.ОбщийМодуль(\n\t\"Цель\");", 2),
            (
                "М = ОбщийМодуль( // имя ниже\r\n\r\n\t// вот\r\n\t\"Цель\"\r\n);",
                4,
            ),
            ("М = ОбщийМодуль(\"Цель\"\n);", 1),
        ] {
            assert_eq!(found(code), [module(line)], "{code}");
        }
        assert_eq!(
            found("М = ОбщийМодуль(\n\"РегистрыСведений.Цены\"); Д = ОбщийМодуль(\"Цель\");"),
            [
                (
                    "InformationRegister.Цены".to_string(),
                    "full_name_via_literal",
                    2
                ),
                module(2)
            ]
        );
        for code in [
            "М = ОбщийМодуль(\n\"Цель\" + Имя);",
            "М = ОбщийМодуль(\n\"Цель\"\n+ Имя);",
            "М = ОбщийМодуль(\n\"Цель\", Имя);",
            "М = ОбщийМодуль(\nИмя, \"Цель\");",
            "М = ОбщийМодуль(\n\"Не имя\");",
        ] {
            assert_eq!(found(code), [], "{code}");
        }
    }

    /// #192: ссылка и имя типа с пространством имён — не запрос, а часть имени,
    /// склеенная с переменной, и настоящий запрос остаются `query`.
    #[test]
    fn links_and_xdto_types_are_not_queries() {
        for (literal, kind) in [
            ("e1cib/list/Справочник.Товары", "full_name_via_literal"),
            (
                "E1CIB/command/Справочник.Товары.Команда.Список",
                "full_name_via_literal",
            ),
            (
                "{http://v8.1c.ru/edi/EnterpriseData/1.8}Справочник.Товары",
                "full_name_via_literal",
            ),
            ("Справочник.Товары", "full_name_via_literal"),
            ("Справочник.Товары.", "query"),
            ("ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Товары КАК Т", "query"),
            ("{ВЫБРАТЬ Т.Ссылка} ИЗ Справочник.Товары КАК Т", "query"),
        ] {
            let found: Vec<_> = extract_code_usages(&format!("А = \"{literal}\";"))
                .into_iter()
                .map(|u| (u.object_ref, u.usage_kind))
                .collect();
            assert_eq!(found, [("Catalog.Товары".to_string(), kind)], "{literal}");
        }
    }

    /// Непокрытые формы не извлекаются вовсе: имя не литерал, склейка, второй
    /// аргумент, имя с пробелом, часть длинного
    /// идентификатора (`ОбщегоНазначенияОбщийМодуль(…)` — обёртка БСП).
    #[test]
    fn common_module_literal_ignored_outside_real_code_or_without_single_literal() {
        assert!(extra_kinds("Модуль = ОбщийМодуль(Имя);").is_empty());
        assert!(extra_kinds("Модуль = ОбщийМодуль(\"Обмен\" + Суффикс);").is_empty());
        assert!(extra_kinds("Модуль = ОбщийМодуль(\"Обмен\", Параметр);").is_empty());
        assert!(extra_kinds("Модуль = ОбщийМодуль(\"Обмен Данными\");").is_empty());
        assert!(extra_kinds("Модуль = ОбщийМодуль(\"\");").is_empty());
        assert!(extra_kinds("Модуль = ОбщегоНазначенияОбщийМодуль(\"Обмен\");").is_empty());
        assert!(extra_kinds("// ОбщийМодуль(\"Обмен\")").is_empty());
        assert!(extra_kinds("С = \"ОбщийМодуль(\"\"Обмен\"\")\";").is_empty());
    }

    /// #149: запись БСП с модулем слева и менеджер объекта во множественном числе.
    /// Единственное число находит базовый разбор — вторая строка не появляется.
    #[test]
    fn common_module_literal_through_module_and_manager() {
        for (code, expected) in [
            (
                "М = ОбщегоНазначения.ОбщийМодуль(\"Цель\");",
                ("CommonModule.Цель", "common_module_via_literal"),
            ),
            (
                "M = Common.CommonModule(\"Target\");",
                ("CommonModule.Target", "common_module_via_literal"),
            ),
            (
                "М = ОбщегоНазначения.ОбщийМодуль(\"РегистрыСведений.Цены\");",
                ("InformationRegister.Цены", "full_name_via_literal"),
            ),
            (
                "М = ОбщийМодуль(\"Справочники.Организации\");",
                ("Catalog.Организации", "full_name_via_literal"),
            ),
            (
                "М = ОбщегоНазначения.ОбщийМодуль(\"РегистрСведений.Цены\");",
                ("InformationRegister.Цены", "full_name_via_literal"),
            ),
        ] {
            let found = extract_code_usages_for_index(code, None);
            let got: Vec<_> = found
                .iter()
                .map(|u| (u.object_ref.as_str(), u.usage_kind))
                .collect();
            assert_eq!(got, [expected], "{code}");
        }
        for code in [
            "М = ОбщегоНазначения.ОбщийМодуль(\"Неизвестное.Имя\");",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Имя.Лишнее\");",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.\");",
            "М = ОбщегоНазначения.ОбщийМодуль(\"Цель\" + Суффикс);",
        ] {
            let found = extract_code_usages_for_index(code, None);
            assert!(found.is_empty(), "{code}: {found:?}");
        }
    }

    /// Соседние извлечения на той же строке не ломаются (маркер литерала).
    #[test]
    fn common_module_literal_does_not_break_neighbour_usages() {
        // Весь набор индексатора: `manager` приходит из базового разбора,
        // наш строковый канал — из дополнительных.
        let r = extract_code_usages_for_index(
            "Схема = ПолучитьМакет(\"Макет1\"); М = ОбщийМодуль(\"Обмен\"); Д = Документы.Заказ;",
            None,
        );
        let got: Vec<(&str, &str)> = r
            .iter()
            .map(|u| (u.object_ref.as_str(), u.usage_kind))
            .collect();
        assert!(
            got.contains(&("CommonModule.Обмен", "common_module_via_literal")),
            "{r:?}"
        );
        assert!(
            r.iter()
                .any(|u| u.usage_kind == "template_call"
                    && u.member_path.as_deref() == Some("Макет1")),
            "{r:?}"
        );
        assert!(got.contains(&("Document.Заказ", "manager")), "{r:?}");
    }

    // ── common_picture / style_item (D1: ссылки на картинки и элементы стиля) ──

    #[test]
    fn picture_library_in_code_is_common_picture() {
        // RU-форма обращения к общей библиотеке картинок (реальный синтаксис).
        let r = extra_kinds("Картинка = БиблиотекаКартинок.Комментарий;");
        assert_eq!(
            r,
            vec![(
                "CommonPicture.Комментарий".to_string(),
                None,
                "common_picture"
            )]
        );
        // EN-форма свойства глобального контекста.
        let r = extra_kinds("Pic = PictureLibrary.Answer;");
        assert_eq!(
            r,
            vec![("CommonPicture.Answer".to_string(), None, "common_picture")]
        );
        // Форма метаданного (в XML встречается как CommonPicture.X).
        let r = extra_kinds("P = CommonPicture.Информация32;");
        assert_eq!(
            r,
            vec![(
                "CommonPicture.Информация32".to_string(),
                None,
                "common_picture"
            )]
        );
    }

    #[test]
    fn style_collection_in_code_is_style_item() {
        let r = extra_kinds("Цвет = ЦветаСтиля.ПросроченныеДанныеЦвет;");
        assert_eq!(
            r,
            vec![(
                "StyleItem.ПросроченныеДанныеЦвет".to_string(),
                None,
                "style_item"
            )]
        );
        let r = extra_kinds("Ш = ШрифтыСтиля.КрупныйШрифтТекста;");
        assert_eq!(
            r,
            vec![(
                "StyleItem.КрупныйШрифтТекста".to_string(),
                None,
                "style_item"
            )]
        );
        let r = extra_kinds("C = StyleColors.AccentColor;");
        assert_eq!(
            r,
            vec![("StyleItem.AccentColor".to_string(), None, "style_item")]
        );
    }

    #[test]
    fn picture_and_style_ignored_in_strings_and_comments() {
        // В строке/комментарии это текст, а не обращение.
        assert!(extra_kinds("С = \"БиблиотекаКартинок.Папка\";").is_empty());
        assert!(extra_kinds("// ЦветаСтиля.ЦветФонаФормы").is_empty());
    }

    /// E4: метод коллекции и доступ к полю НЕ являются ссылками на объекты
    /// метаданных (ложный класс «метод библиотеки / доступ к полю»).
    #[test]
    fn picture_library_method_and_field_access_are_not_usages() {
        // (а) метод коллекции: `БиблиотекаКартинок.Есть(Имя)` — метод, а не
        // обращение к объекту `CommonPicture.Есть`.
        assert!(
            extra_kinds("Если БиблиотекаКартинок.Есть(Имя) Тогда").is_empty(),
            "метод библиотеки картинок не должен давать common_picture"
        );
        // (б) доступ к полю объекта: `<Объект>.БиблиотекаКартинок.Комментарий`.
        assert!(
            extra_kinds("К = МойОбъект.БиблиотекаКартинок.Комментарий;").is_empty(),
            "поле объекта не должно давать common_picture"
        );
        // То же правило для элементов стиля.
        assert!(extra_kinds("Ц = МойОбъект.ЦветаСтиля.ЦветФона;").is_empty());
        assert!(extra_kinds("Ш = МойОбъект.ШрифтыСтиля.Шрифт;").is_empty());
        assert!(extra_kinds("Р = МойОбъект.РамкиСтиля.Рамка;").is_empty());
        // Настоящее обращение (без метода/поля) остаётся видимым.
        let r = extra_kinds("К = БиблиотекаКартинок.Комментарий;");
        assert_eq!(
            r,
            vec![(
                "CommonPicture.Комментарий".to_string(),
                None,
                "common_picture"
            )]
        );
        // И обычная ссылка на элемент стиля тоже.
        let r = extra_kinds("Ц = ЦветаСтиля.ПросроченныеДанныеЦвет;");
        assert_eq!(
            r,
            vec![(
                "StyleItem.ПросроченныеДанныеЦвет".to_string(),
                None,
                "style_item"
            )]
        );
    }

    #[test]
    fn xml_usages_extract_picture_and_style_forms() {
        let xml = r#"<Form>
  <Picture><xr:Ref>CommonPicture.Напоминание</xr:Ref></Picture>
  <TextColor>style:ПросроченныеДанныеЦвет</TextColor>
  <dcscor:value xsi:type="v8ui:Color">style:НедоступныеДанныеЦвет</dcscor:value>
</Form>"#;
        let r = extract_xml_usages(xml);
        let got: Vec<(String, &str, usize)> = r
            .iter()
            .map(|u| (u.object_ref.clone(), u.usage_kind, u.line))
            .collect();
        assert_eq!(
            got,
            vec![
                ("CommonPicture.Напоминание".to_string(), "common_picture", 2),
                (
                    "StyleItem.ПросроченныеДанныеЦвет".to_string(),
                    "style_item",
                    3
                ),
                (
                    "StyleItem.НедоступныеДанныеЦвет".to_string(),
                    "style_item",
                    4
                ),
            ],
            "{r:?}"
        );
        // Ключи в нижнем регистре — регистронезависимый поиск без UDF.
        assert_eq!(r[1].object_ref_key, "styleitem.просроченныеданныецвет");
    }

    #[test]
    fn xml_usages_ignore_namespace_and_manifest_like_text() {
        // `xmlns:style="..."` — объявление пространства имён, не ссылка.
        let xml = r#"<MetaDataObject xmlns:style="http://v8.1c.ru/8.1/data/ui/style" xmlns:xsi="x" version="2.13"/>"#;
        assert!(
            extract_xml_usages(xml).is_empty(),
            "{:?}",
            extract_xml_usages(xml)
        );
        // Пустой идентификатор после маркера не даёт обращения.
        assert!(extract_xml_usages("<a>style:</a>").is_empty());
    }

    // ── #121: полные имена формы и предопределённого значения ──────────────

    fn usage(
        object_ref: &str,
        member: Option<&str>,
        kind: &'static str,
    ) -> (String, Option<String>, &'static str) {
        (object_ref.to_string(), member.map(str::to_string), kind)
    }

    #[test]
    fn form_full_name_in_call_argument_is_not_query() {
        // Реальные строки УТ: БизнесСетьКлиент, строка 195.
        assert_eq!(
            kinds(
                "\tОткрытьФорму(\"Обработка.БизнесСеть.Форма.ПоискДокументаПоQRКоду\", , ЭтотОбъект);"
            ),
            vec![usage(
                "DataProcessor.БизнесСеть",
                Some("Form.ПоискДокументаПоQRКоду"),
                "form_via_literal"
            )]
        );
        assert_eq!(
            kinds("Ф = ПолучитьФорму(\"Документ.ЗаказКлиента.Форма.ФормаДокумента\");"),
            vec![usage(
                "Document.ЗаказКлиента",
                Some("Form.ФормаДокумента"),
                "form_via_literal"
            )]
        );
        // Английские функции и сегмент `Form`.
        assert_eq!(
            kinds("OpenForm(\"Catalog.Items.Form.ItemForm\", Params);"),
            vec![usage(
                "Catalog.Items",
                Some("Form.ItemForm"),
                "form_via_literal"
            )]
        );
        assert_eq!(
            kinds("F = GetForm(\"Document.Order.ListForm\");"),
            vec![usage(
                "Document.Order",
                Some("ListForm"),
                "form_via_literal"
            )]
        );
        // Стандартная форма без сегмента `Форма` и объект без формы.
        assert_eq!(
            kinds("ОткрытьФорму(\"Справочник.Номенклатура.ФормаСписка\");"),
            vec![usage(
                "Catalog.Номенклатура",
                Some("ФормаСписка"),
                "form_via_literal"
            )]
        );
        assert_eq!(
            kinds("ОткрытьФорму(\"Отчет.Продажи\");"),
            vec![usage("Report.Продажи", None, "form_via_literal")]
        );
    }

    #[test]
    fn predefined_value_full_name_in_call_argument_is_not_query() {
        // Реальная строка УТ: АнкетированиеКлиент, строка 213.
        assert_eq!(
            kinds(
                "\t\tЕсли Вопрос.ТипОтвета = ПредопределенноеЗначение(\"Перечисление.ТипыОтветовНаВопрос.ОдинВариантИз\") Тогда"
            ),
            vec![usage(
                "Enum.ТипыОтветовНаВопрос",
                Some("ОдинВариантИз"),
                "predefined_via_literal"
            )]
        );
        assert_eq!(
            kinds("X = PredefinedValue(\"Catalog.Currencies.EmptyRef\");"),
            vec![usage(
                "Catalog.Currencies",
                Some("EmptyRef"),
                "predefined_via_literal"
            )]
        );
    }

    #[test]
    fn query_and_manager_keep_their_kind_next_to_literal_calls() {
        // ЗНАЧЕНИЕ внутри текста запроса остаётся `query`.
        assert_eq!(
            kinds(
                "Запрос.Текст = \"ГДЕ Т.Статус = ЗНАЧЕНИЕ(Перечисление.ТипыОтветовНаВопрос.ОдинВариантИз)\";"
            ),
            vec![usage("Enum.ТипыОтветовНаВопрос", Some("ОдинВариантИз"), "query")]
        );
        // Настоящий запрос к тому же объекту в одной строке с вызовом.
        assert_eq!(
            kinds(
                "ОткрытьФорму(\"Документ.ЗаказКлиента.Форма.ФормаДокумента\"); Т = \"ВЫБРАТЬ * ИЗ Документ.ЗаказКлиента\";"
            ),
            vec![
                usage("Document.ЗаказКлиента", Some("Form.ФормаДокумента"), "form_via_literal"),
                usage("Document.ЗаказКлиента", None, "query"),
            ]
        );
        // Обращение через менеджер сохраняет вид.
        assert_eq!(
            kinds("Ф = Документы.ЗаказКлиента.ПолучитьФорму(\"ФормаДокумента\");"),
            vec![usage("Document.ЗаказКлиента", None, "manager")]
        );
        // Склейка остаётся частью собираемого текста — прежний разбор.
        let src = "ОткрытьФорму(\"Документ.ЗаказКлиента.Форма.\" + Имя);";
        assert!(
            kinds(src).iter().all(|(_, _, kind)| *kind == "query"),
            "{src}: {:?}",
            kinds(src)
        );
        // #129: отдельное полное имя формы вне вызова (переменная, метод чужого
        // объекта) — форма; прочее отдельное имя — общий строковый вид.
        for src in [
            "Имя = \"Документ.ЗаказКлиента.Форма.ФормаДокумента\"; ОткрытьФорму(Имя);",
            "Объект.ОткрытьФорму(\"Документ.ЗаказКлиента.Форма.ФормаДокумента\");",
        ] {
            assert_eq!(
                kinds(src),
                vec![usage(
                    "Document.ЗаказКлиента",
                    Some("Form.ФормаДокумента"),
                    "form_via_literal"
                )],
                "{src}"
            );
        }
        assert_eq!(
            kinds("Сообщить(\"Перечисление.ТипыОтветовНаВопрос.ОдинВариантИз\");"),
            vec![usage(
                "Enum.ТипыОтветовНаВопрос",
                Some("ОдинВариантИз"),
                "full_name_via_literal"
            )]
        );
        // Неразобранный аргумент вызова — отдельное полное имя: точка маршрута,
        // лишний сегмент формы.
        assert_eq!(
            kinds("X = ПредопределенноеЗначение(\"БизнесПроцесс.Задание.ТочкаМаршрута.Старт\");"),
            vec![usage(
                "BusinessProcess.Задание",
                Some("ТочкаМаршрута"),
                "full_name_via_literal"
            )]
        );
        assert_eq!(
            kinds("ОткрытьФорму(\"Документ.ЗаказКлиента.Форма.ФормаДокумента.Лишний\");"),
            vec![usage(
                "Document.ЗаказКлиента",
                Some("Форма"),
                "full_name_via_literal"
            )]
        );
        assert!(kinds("ОткрытьФорму(\"Неизвестно.X.Форма.Y\");").is_empty());
    }

    // ── #129: полные имена вне текста запроса ─────────────────────────────

    #[test]
    fn open_form_with_argument_on_next_line_is_form() {
        // Аргумент ОткрытьФорму перенесён на новую строку.
        for (src, object, member) in [
            (
                "ОткрытьФорму(\n\t\"Отчет.ОтчетПример.ФормаОбъекта\",\n\tПараметры);",
                "Report.ОтчетПример",
                "ФормаОбъекта",
            ),
            (
                "OpenForm(\n    \"Catalog.Goods.ChoiceForm\", Params);",
                "Catalog.Goods",
                "ChoiceForm",
            ),
            (
                "ОткрытьФорму(\n\n\t\"Справочник.Товары.Форма.ФормаЭлемента\")",
                "Catalog.Товары",
                "Form.ФормаЭлемента",
            ),
        ] {
            assert_eq!(
                kinds(src),
                vec![usage(object, Some(member), "form_via_literal")],
                "{src}"
            );
        }
        // Предопределённое значение с аргументом на новой строке.
        assert_eq!(
            kinds("X = PredefinedValue(\n\"Catalog.Currencies.EmptyRef\");"),
            vec![usage(
                "Catalog.Currencies",
                Some("EmptyRef"),
                "predefined_via_literal"
            )]
        );
    }

    #[test]
    fn form_full_names_in_assignment_and_comparison_are_forms() {
        for (src, member) in [
            (
                "ИмяФормы = \"Справочник.Товары.ФормаВыбора\";",
                "ФормаВыбора",
            ),
            ("FormName = \"Catalog.Goods.ChoiceForm\";", "ChoiceForm"),
            ("FormName = \"Catalog.Goods.ListForm\";", "ListForm"),
            ("FormName = \"Catalog.Goods.ObjectForm\";", "ObjectForm"),
            (
                "Если Форма.ИмяФормы = \"Справочник.Товары.Форма.ФормаЭлемента\" Тогда",
                "Form.ФормаЭлемента",
            ),
            (
                "If ThisForm.FormName = \"Catalog.Goods.Form.ItemForm\" Then",
                "Form.ItemForm",
            ),
        ] {
            let got = kinds(src);
            assert_eq!(got.len(), 1, "{src}: {got:?}");
            assert_eq!(got[0].1.as_deref(), Some(member), "{src}");
            assert_eq!(got[0].2, "form_via_literal", "{src}");
        }
    }

    #[test]
    fn data_lock_add_is_lock_array_add_is_not() {
        let src = "Процедура Записать()\n\
                   \tБлокировка = Новый БлокировкаДанных;\n\
                   \tЭлемент = Блокировка.Добавить(\"РегистрСведений.Цены\");\n\
                   \tМассив = Новый Массив;\n\
                   \tМассив.Добавить(\"Документ.ЗаказКлиента\");\n\
                   КонецПроцедуры";
        assert_eq!(
            kinds(src),
            vec![
                usage("InformationRegister.Цены", None, "data_lock_via_literal"),
                usage("Document.ЗаказКлиента", None, "full_name_via_literal"),
            ]
        );
        // Английский вариант, аргумент на новой строке.
        let src = "Procedure Lock()\n\
                   \tDataLock = New DataLock;\n\
                   \tItem = DataLock.Add(\n\
                   \t\t\"InformationRegister.Prices\");\n\
                   EndProcedure";
        assert_eq!(
            kinds(src),
            vec![usage(
                "InformationRegister.Prices",
                None,
                "data_lock_via_literal"
            )]
        );
    }

    #[test]
    fn data_lock_scope_ends_with_procedure_and_reassignment() {
        // Переменная блокировки другой процедуры — не блокировка.
        let src = "Процедура А()\n\
                   \tБлокировка = Новый БлокировкаДанных;\n\
                   КонецПроцедуры\n\
                   Процедура Б()\n\
                   \tБлокировка.Добавить(\"РегистрСведений.Цены\");\n\
                   КонецПроцедуры";
        assert_eq!(
            kinds(src),
            vec![usage(
                "InformationRegister.Цены",
                None,
                "full_name_via_literal"
            )]
        );
        // Переприсвоенная переменная — тоже.
        let src = "Блокировка = Новый БлокировкаДанных;\n\
                   Блокировка = Новый Массив;\n\
                   Блокировка.Добавить(\"РегистрСведений.Цены\");";
        assert_eq!(
            kinds(src),
            vec![usage(
                "InformationRegister.Цены",
                None,
                "full_name_via_literal"
            )]
        );
        // Метод с тем же именем на цепочке — не голая переменная.
        let src = "Блокировка = Новый БлокировкаДанных;\n\
                   Объект.Блокировка.Добавить(\"РегистрСведений.Цены\");";
        assert_eq!(
            kinds(src),
            vec![usage(
                "InformationRegister.Цены",
                None,
                "full_name_via_literal"
            )]
        );
    }

    #[test]
    fn query_texts_keep_query_kind() {
        // Однострочный запрос, многострочный запрос с отдельной строкой пути и
        // путь, склеенный с текстом запроса.
        for (src, object) in [
            ("Т = \"SELECT * FROM Catalog.Goods\";", "Catalog.Goods"),
            (
                "Запрос.Текст = \"ВЫБРАТЬ\n\t|\tТ.Ссылка\n\t|ИЗ\n\t|\tСправочник.Товары\n\t|\tКАК Т\";",
                "Catalog.Товары",
            ),
            (
                "Запрос.Текст = \"ВЫБРАТЬ\n\t|Справочник.Товары\n\t|\";",
                "Catalog.Товары",
            ),
            ("Т = \"SELECT * FROM \" + \"Catalog.Goods\";", "Catalog.Goods"),
            ("Т = \"Справочник.Товары\" + Условие;", "Catalog.Товары"),
            (
                "Т = \"ВЫБРАТЬ * ИЗ \" +\n\t\"Справочник.Товары\";",
                "Catalog.Товары",
            ),
        ] {
            assert_eq!(
                kinds(src),
                vec![usage(object, None, "query")],
                "{src}"
            );
        }
    }

    #[test]
    fn other_standalone_names_get_general_literal_kind() {
        assert_eq!(
            kinds("МД = Метаданные.НайтиПоПолномуИмени(\"Справочник.Товары\");"),
            vec![usage("Catalog.Товары", None, "full_name_via_literal")]
        );
        // Тип-ссылка сохраняет свой вид.
        assert_eq!(
            kinds("Т = Тип(\"СправочникСсылка.Товары\");"),
            vec![usage("Catalog.Товары", None, "ref_type")]
        );
        // Неизвестный тип ничего не даёт.
        assert!(kinds("Х = \"Неизвестно.Товары\";").is_empty());
    }
}
