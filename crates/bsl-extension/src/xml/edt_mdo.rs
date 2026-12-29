// Парсер формата 1C:EDT (`.mdo`) — аналог парсеров формата Конфигуратора
// (configuration.rs / object_attributes.rs), но под раскладку и схему EDT.
//
// Отличия EDT от выгрузки Конфигуратора (DumpConfigToFiles):
//   * объект лежит в ПОДКАТАЛОГЕ: `Catalogs/<Имя>/<Имя>.mdo` (а не `Catalogs/<Имя>.xml`);
//   * корневой тег — `mdclass:Catalog` (ns `g5.1c.ru/v8/dt/metadata/mdclass`),
//     а не `MetaDataObject><Catalog`;
//   * теги camelCase: `<attributes>`/`<dimensions>`/`<resources>`/`<tabularSections>`/
//     `<enumValues>`/`<type>`/`<types>`/`<name>`/`<synonym>`/`<fillChecking>`;
//   * реквизит БЕЗ обёртки `<Properties>`; ТЧ-реквизиты — это `<attributes>`
//     ВНУТРИ `<tabularSections>`;
//   * синоним — `<synonym><key>ru</key><value>...</value></synonym>` (рядом
//     `<toolTip>` с такой же формой — берём value только из synonym);
//   * тип в платформенной нотации БЕЗ префикса `cfg:`: `CatalogRef.Номенклатура`,
//     `String`, `Number`, `Date`, `Boolean`, `DefinedType.X`, `AnyRef`;
//   * движения документа — `<registerRecords>AccumulationRegister.X</registerRecords>`
//     (значение уже каноническое имя регистра).
//
// Результат пишется в ТЕ ЖЕ структуры (ObjectStructure / DataLinkEdge) и таблицы,
// что и формат Конфигуратора — поэтому все downstream-инструменты
// (get_object_structure / get_data_links / get_register_writers / find_references /
// get_object_profile / bsl_sql) работают без изменений.

use anyhow::Result;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use super::event_subscriptions::EventSubscription;
use super::forms::FormHandler;
use super::{general_ref_text, metadata_reference, BytesTextExt, PROPERTY_REF_MAIN_DCS};

use super::object_attributes::{
    classify_content_type, classify_type, pretty_types, value_type_edges, DataLinkEdge,
    ObjectStructure, StructField, StructTabular,
};

/// Имя тега без namespace-префикса (`mdclass:Catalog` → `Catalog`).
fn local_name(name: &str) -> &str {
    match name.rfind(':') {
        Some(i) => &name[i + 1..],
        None => name,
    }
}

/// Нормализовать тип `.mdo` (платформенная нотация без `cfg:`) в вид, который
/// понимают существующие `pretty_one_type` / `classify_type` (`cfg:`/`xs:`).
/// Так EDT-парсер переиспользует и человекочитаемое имя типа (русская нотация
/// для `attributes_json`), и классификацию ссылок (для `data_links`).
pub(crate) fn edt_type_to_cfg(t: &str) -> String {
    let t = t.trim();
    match t {
        "String" => return "xs:string".to_string(),
        "Number" => return "xs:decimal".to_string(),
        "Boolean" => return "xs:boolean".to_string(),
        "Date" | "DateTime" | "Time" => return "xs:dateTime".to_string(),
        _ => {}
    }
    // Ссылочные и определяемые типы → префикс `cfg:` (classify_type/pretty_one_type
    // ждут именно его). `CatalogRef.X`, `DocumentRef.X`, `EnumRef.X`, `AnyRef`,
    // `DefinedType.X`, обобщённый `CatalogRef` (без имени).
    if t == "AnyRef"
        || t.ends_with("Ref")
        || t.contains("Ref.")
        || t.starts_with("DefinedType.")
        || t.starts_with("Characteristic.")
    {
        return format!("cfg:{}", t);
    }
    // Прочие платформенные типы (UUID, ValueStorage, ...) — как есть: для
    // структуры покажутся как есть, для data_links classify_type вернёт None.
    t.to_string()
}

/// Привести имя свойства из EDT-нотации (camelCase: `realTimePosting`) к
/// PascalCase Конфигуратора (`RealTimePosting`) — чтобы ключи секций
/// posting/properties совпадали с форматом выгрузки.
fn cap_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(f) => f.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

#[derive(PartialEq, Clone, Copy)]
enum FieldKind {
    Attribute,
    TabAttr,
    Dimension,
    Resource,
    AddressingAttribute,
    EnumValue,
    Command,
}

struct FieldBuild {
    kind: FieldKind,
    name: Option<String>,
    types: Vec<String>,
    synonym: Option<String>,
    required: bool,
    /// `<indexing>`, если не DontIndex.
    indexing: Option<String>,
}

impl FieldBuild {
    fn new(kind: FieldKind) -> Self {
        FieldBuild {
            kind,
            name: None,
            types: Vec::new(),
            synonym: None,
            required: false,
            indexing: None,
        }
    }
}

/// Распарсить `.mdo` объекта в полную структуру (реквизиты/ТЧ/измерения/ресурсы/
/// значения перечисления/свойства проведения/команды) — для `attributes_json`.
pub fn parse_mdo_structure_xml(content: &str) -> Result<ObjectStructure> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut out = ObjectStructure::default();
    let mut buf = Vec::new();

    #[derive(PartialEq)]
    enum T {
        None,
        FieldName,
        TabName,
        TypeValue,
        SynKey,
        SynValue,
        FillChecking,
        Indexing,
        PostingProp,
        HeaderProp,
        Owner,
        PredefName,
        ValueType,
    }

    let mut in_std = false;
    let mut in_tabular = false;
    let mut cur_tab: Option<usize> = None;
    let mut expecting_tab_name = false;
    let mut field: Option<FieldBuild> = None;
    let mut in_type = false;
    // `<synonym>` поля или самой табличной части: каждый язык отдельным элементом.
    let mut in_synonym = false;
    let mut syn_lang = String::new();
    // Предопределённые элементы: `<predefined><items><name>...</name>...`.
    // Внутри `<items>` берём только первый `<name>` (дальше идут description/code).
    let mut in_predefined = false;
    let mut in_predef_item = false;
    let mut took_predef_name = false;
    // `<type>` на уровне САМОГО объекта (не поля) — тип значения ПВХ/константы.
    let mut in_obj_type = false;
    // Глубина вложенности: корневой тег объекта — 1, его прямые дети — 2.
    // Нужна, чтобы `owners`/`predefined`/`type` брались только у самого объекта:
    // у ПВХ такие же теги есть внутри предопределённых элементов, и без границы
    // тип значения объекта смешивается с типами каждого предопределённого вида.
    let mut depth: usize = 0;
    let mut tt = T::None;
    let mut cur_posting_prop: Option<String> = None;
    let mut cur_header_prop: Option<String> = None;
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                depth += 1;
                if local == "standardAttributes" {
                    in_std = true;
                    buf.clear();
                    continue;
                }
                if in_std {
                    buf.clear();
                    continue;
                }
                match local {
                    "tabularSections" => {
                        in_tabular = true;
                        expecting_tab_name = true;
                        out.tabular_sections.push(StructTabular {
                            name: String::new(),
                            synonym: None,
                            attributes: Vec::new(),
                        });
                        cur_tab = Some(out.tabular_sections.len() - 1);
                    }
                    "attributes" => {
                        field = Some(FieldBuild::new(if in_tabular {
                            FieldKind::TabAttr
                        } else {
                            FieldKind::Attribute
                        }));
                    }
                    "dimensions" => field = Some(FieldBuild::new(FieldKind::Dimension)),
                    "resources" => field = Some(FieldBuild::new(FieldKind::Resource)),
                    "addressingAttributes" => {
                        field = Some(FieldBuild::new(FieldKind::AddressingAttribute));
                    }
                    "enumValues" => field = Some(FieldBuild::new(FieldKind::EnumValue)),
                    "commands" => field = Some(FieldBuild::new(FieldKind::Command)),
                    "name" => {
                        if let Some(f) = field.as_ref() {
                            if f.name.is_none() {
                                tt = T::FieldName;
                            }
                        } else if expecting_tab_name {
                            tt = T::TabName;
                        } else if in_predef_item && !took_predef_name {
                            tt = T::PredefName;
                        }
                    }
                    // Владельцы подчинённого справочника: `<owners>Catalog.X</owners>`.
                    "owners" => {
                        if field.is_none() && depth == 2 {
                            tt = T::Owner;
                        }
                    }
                    // Тип значения плана счетов — виды субконто:
                    // `<extDimensionTypes>ChartOfCharacteristicTypes.X</...>`.
                    "extDimensionTypes" => {
                        if field.is_none() && depth == 2 {
                            tt = T::ValueType;
                        }
                    }
                    "predefined" => {
                        if depth == 2 {
                            in_predefined = true;
                        }
                    }
                    // Элементы блока `<predefined>` — его прямые `<items>`, а внутри
                    // группы — `<content>` или, у плана счетов, `<childItems>`.
                    "items" | "content" | "childItems"
                        if in_predefined && (depth == 3 || local != "items") =>
                    {
                        in_predef_item = true;
                        took_predef_name = false;
                    }
                    "synonym" => {
                        if field.is_some() || (in_tabular && depth == 3) {
                            in_synonym = true;
                            syn_lang.clear();
                        }
                    }
                    "key" if in_synonym => tt = T::SynKey,
                    "value" if in_synonym => tt = T::SynValue,
                    "type" => {
                        if field.is_some() {
                            in_type = true;
                        } else if depth == 2 {
                            // `<type>` прямо под корнем — тип значения самого
                            // объекта (ПВХ, константа, определяемый тип). Такие
                            // же теги внутри предопределённых элементов лежат
                            // глубже и сюда не попадают.
                            in_obj_type = true;
                        }
                    }
                    "types" => {
                        if field.is_some() && in_type {
                            tt = T::TypeValue;
                        } else if field.is_none() && in_obj_type {
                            tt = T::ValueType;
                        }
                    }
                    "fillChecking" => {
                        if field.is_some() {
                            tt = T::FillChecking;
                        }
                    }
                    "indexing" => {
                        if field.is_some() {
                            tt = T::Indexing;
                        }
                    }
                    "posting"
                    | "realTimePosting"
                    | "registerRecordsDeletion"
                    | "registerRecordsWritingOnPost" => {
                        if field.is_none() {
                            cur_posting_prop = Some(cap_first(local));
                            tt = T::PostingProp;
                        }
                    }
                    "informationRegisterPeriodicity"
                    | "writeMode"
                    | "registerType"
                    | "numberType"
                    | "numberLength"
                    | "numberPeriodicity"
                    | "checkUnique"
                    | "autonumbering"
                    | "hierarchical"
                    | "codeLength"
                    | "descriptionLength" => {
                        if field.is_none() {
                            cur_header_prop = Some(cap_first(local));
                            tt = T::HeaderProp;
                        }
                    }
                    // Свойства адресации задачи — только у самого объекта:
                    // внутри реквизитов адресации есть свои теги адресации.
                    "addressing" | "mainAddressingAttribute" | "currentPerformer" => {
                        if field.is_none() && depth == 2 {
                            cur_header_prop = Some(cap_first(local));
                            tt = T::HeaderProp;
                        }
                    }
                    // Регламентное задание: вызываемая процедура и параметры
                    // перезапуска. `predefined` сюда не входит: в EDT это имя
                    // занято блоком предопределённых элементов справочника.
                    "methodName" | "use" | "restartCountOnFailure" | "restartIntervalOnFailure"
                        if field.is_none() && depth == 2 =>
                    {
                        cur_header_prop = Some(cap_first(local));
                        tt = T::HeaderProp;
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(t)) => {
                if tt == T::None {
                    buf.clear();
                    continue;
                }
                let txt = t.unescape().unwrap_or_default();
                acc.push_str(&txt);
            }
            Ok(Event::GeneralRef(r)) => {
                if tt != T::None {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(e)) => {
                if tt != T::None {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    match tt {
                        T::FieldName => {
                            if let Some(f) = field.as_mut() {
                                if !txt.is_empty() {
                                    f.name = Some(txt);
                                }
                            }
                        }
                        T::TabName => {
                            if !txt.is_empty() {
                                if let Some(i) = cur_tab {
                                    out.tabular_sections[i].name = txt;
                                }
                                expecting_tab_name = false;
                            }
                        }
                        T::TypeValue => {
                            if let Some(f) = field.as_mut() {
                                if !txt.is_empty() {
                                    f.types.push(edt_type_to_cfg(&txt));
                                }
                            }
                        }
                        T::SynKey => syn_lang = txt,
                        // Русская подпись главнее, иначе первая непустая — как у
                        // выгрузки Конфигуратора.
                        T::SynValue => {
                            let synonym = match (field.as_mut(), cur_tab) {
                                (Some(f), _) => Some(&mut f.synonym),
                                (None, Some(i)) => Some(&mut out.tabular_sections[i].synonym),
                                (None, None) => None,
                            };
                            if let Some(synonym) = synonym {
                                if !txt.is_empty() && (synonym.is_none() || syn_lang == "ru") {
                                    *synonym = Some(txt);
                                }
                            }
                        }
                        T::FillChecking => {
                            if let Some(f) = field.as_mut() {
                                f.required = txt == "ShowError";
                            }
                        }
                        T::Indexing => {
                            if let Some(f) = field.as_mut() {
                                if !txt.is_empty() && txt != "DontIndex" {
                                    f.indexing = Some(txt);
                                }
                            }
                        }
                        T::PostingProp => {
                            if let Some(p) = cur_posting_prop.take() {
                                if !txt.is_empty() {
                                    out.posting.push((p, txt));
                                }
                            }
                        }
                        T::Owner => {
                            if !txt.is_empty() {
                                out.owners.push(txt);
                            }
                        }
                        T::PredefName => {
                            if !txt.is_empty() {
                                out.predefined.push(txt);
                                took_predef_name = true;
                            }
                        }
                        T::ValueType => {
                            if !txt.is_empty() {
                                let cfg = edt_type_to_cfg(&txt);
                                out.value_types
                                    .push(pretty_types(std::slice::from_ref(&cfg)));
                            }
                        }
                        T::HeaderProp => {
                            if let Some(p) = cur_header_prop.take() {
                                if !txt.is_empty() {
                                    out.properties.push((p, txt));
                                }
                            }
                        }
                        T::None => {}
                    }
                    tt = T::None;
                }
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                depth = depth.saturating_sub(1);
                if local == "standardAttributes" {
                    in_std = false;
                    buf.clear();
                    continue;
                }
                if in_std {
                    buf.clear();
                    continue;
                }
                match local {
                    "attributes"
                    | "dimensions"
                    | "resources"
                    | "addressingAttributes"
                    | "enumValues"
                    | "commands" => {
                        if let Some(fb) = field.take() {
                            if let Some(name) = fb.name.filter(|n| !n.is_empty()) {
                                match fb.kind {
                                    FieldKind::EnumValue => {
                                        if let Some(s) = fb.synonym {
                                            if !s.is_empty() && s != name {
                                                out.enum_synonyms.push((name.clone(), s));
                                            }
                                        }
                                        out.enum_values.push(name);
                                    }
                                    FieldKind::Command => {
                                        let syn =
                                            fb.synonym.filter(|s| !s.is_empty() && s != &name);
                                        out.commands.push((name, syn));
                                    }
                                    _ => {
                                        let f = StructField {
                                            name,
                                            type_str: pretty_types(&fb.types),
                                            synonym: fb.synonym,
                                            required: fb.required,
                                            indexing: fb.indexing,
                                            adds_types: false,
                                        };
                                        match fb.kind {
                                            FieldKind::Dimension => out.dimensions.push(f),
                                            FieldKind::Resource => out.resources.push(f),
                                            FieldKind::AddressingAttribute => {
                                                out.addressing_attributes.push(f)
                                            }
                                            FieldKind::TabAttr => match cur_tab {
                                                Some(i) => {
                                                    out.tabular_sections[i].attributes.push(f)
                                                }
                                                None => out.attributes.push(f),
                                            },
                                            _ => out.attributes.push(f),
                                        }
                                    }
                                }
                            }
                        }
                        in_type = false;
                        in_synonym = false;
                    }
                    "tabularSections" => {
                        in_tabular = false;
                        cur_tab = None;
                        expecting_tab_name = false;
                    }
                    "synonym" => in_synonym = false,
                    "type" => {
                        in_type = false;
                        in_obj_type = false;
                    }
                    "predefined" => in_predefined = false,
                    "items" => in_predef_item = false,
                    _ => {}
                }
            }
            Ok(Event::Empty(_)) => {
                tt = T::None;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(anyhow::anyhow!("mdo structure: {}", e)),
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

/// Распарсить `.mdo` объекта в рёбра графа связей данных (`data_links`):
/// ссылочные реквизиты/измерения → рёбра, движения документа
/// (`<registerRecords>` → `recorder`), плюс свойства-ссылки шапки
/// (`<mainDataCompositionSchema>` → `metadata_property`).
pub fn parse_mdo_datalinks_xml(content: &str) -> Result<Vec<DataLinkEdge>> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut edges: Vec<DataLinkEdge> = Vec::new();
    let mut buf = Vec::new();

    #[derive(PartialEq)]
    enum T {
        None,
        FieldName,
        TabName,
        TypeValue,
        RegisterRec,
        OwnerRef,
        /// Свойство шапки, значение которого — ссылка на другой объект
        /// (`<mainDataCompositionSchema>`; см. [`PROPERTY_REF_MAIN_DCS`]).
        PropertyRef,
        /// `<types>` типа значения характеристик ПВХ (#122).
        ValueType,
    }

    let mut in_std = false;
    let mut in_tabular = false;
    let mut cur_tab_name: Option<String> = None;
    let mut expecting_tab_name = false;
    let mut field: Option<FieldBuild> = None;
    let mut in_type = false;
    let mut tt = T::None;
    let mut acc = String::new();
    // Корневой тег объекта — 1, его прямые дети — 2: `<type>` на втором уровне
    // у ПВХ — тип значения характеристик (#122).
    let mut depth = 0usize;
    let mut is_characteristic_types = false;
    let mut in_obj_type = false;
    let mut obj_types: Vec<String> = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                if depth == 1 {
                    is_characteristic_types = local == "ChartOfCharacteristicTypes";
                }
                if local == "standardAttributes" {
                    in_std = true;
                    buf.clear();
                    continue;
                }
                if in_std {
                    buf.clear();
                    continue;
                }
                match local {
                    "tabularSections" => {
                        in_tabular = true;
                        expecting_tab_name = true;
                        cur_tab_name = None;
                    }
                    "attributes" => {
                        field = Some(FieldBuild::new(if in_tabular {
                            FieldKind::TabAttr
                        } else {
                            FieldKind::Attribute
                        }));
                    }
                    "dimensions" => field = Some(FieldBuild::new(FieldKind::Dimension)),
                    // Ресурсы регистров тоже дают ссылочные рёбра — в формате
                    // Конфигуратора они идут как обычные реквизиты (`attr`). Без
                    // этой ветки в выгрузке EDT терялась основная масса ссылок
                    // регистров сведений (E-9).
                    "resources" => field = Some(FieldBuild::new(FieldKind::Resource)),
                    // Реквизит адресации задачи (#153).
                    "addressingAttributes" => {
                        field = Some(FieldBuild::new(FieldKind::AddressingAttribute))
                    }
                    // Владелец подчинённого справочника: `<owners>Catalog.X</owners>`,
                    // значение уже каноническое. Берём только у самого объекта.
                    "owners" => {
                        // В блоке `<extension>` под этим именем стоит признак контроля.
                        if field.is_none() && depth == 2 {
                            tt = T::OwnerRef;
                        }
                    }
                    "name" => {
                        if let Some(f) = field.as_ref() {
                            if f.name.is_none() {
                                tt = T::FieldName;
                            }
                        } else if expecting_tab_name {
                            tt = T::TabName;
                        }
                    }
                    "type" => {
                        if field.is_some() {
                            in_type = true;
                        } else if is_characteristic_types && depth == 2 {
                            in_obj_type = true;
                        }
                    }
                    "types" => {
                        if field.is_some() && in_type {
                            tt = T::TypeValue;
                        } else if field.is_none() && in_obj_type {
                            tt = T::ValueType;
                        }
                    }
                    "registerRecords" if field.is_none() && depth == 2 => {
                        tt = T::RegisterRec;
                    }
                    // Свойство-ссылка шапки: в EDT оно camelCase, в формате
                    // Конфигуратора — `<MainDataCompositionSchema>`. Владелец
                    // свойства — сам объект (`field.is_none()`), значение —
                    // каноническое имя макета. Ребро то же, что у формата
                    // Конфигуратора, — графы двух выгрузок не расходятся.
                    "mainDataCompositionSchema" if field.is_none() && depth == 2 => {
                        tt = T::PropertyRef;
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(t)) => {
                if tt == T::None {
                    buf.clear();
                    continue;
                }
                let txt = t.unescape().unwrap_or_default();
                acc.push_str(&txt);
            }
            Ok(Event::GeneralRef(r)) => {
                if tt != T::None {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(e)) => {
                if tt != T::None {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    match tt {
                        T::FieldName => {
                            if let Some(f) = field.as_mut() {
                                if !txt.is_empty() {
                                    f.name = Some(txt);
                                }
                            }
                        }
                        T::TabName => {
                            if !txt.is_empty() {
                                cur_tab_name = Some(txt);
                                expecting_tab_name = false;
                            }
                        }
                        T::TypeValue => {
                            if let Some(f) = field.as_mut() {
                                if !txt.is_empty() {
                                    f.types.push(edt_type_to_cfg(&txt));
                                }
                            }
                        }
                        T::RegisterRec => {
                            if !txt.is_empty() {
                                edges.push(DataLinkEdge {
                                    from_path: String::new(),
                                    to_object: txt,
                                    link_kind: "recorder",
                                    is_composite: false,
                                    is_universal: false,
                                });
                            }
                        }
                        T::OwnerRef => {
                            if !txt.is_empty() {
                                edges.push(DataLinkEdge {
                                    from_path: String::new(),
                                    to_object: txt,
                                    link_kind: "owner",
                                    is_composite: false,
                                    is_universal: false,
                                });
                            }
                        }
                        // Свойство-ссылка шапки → ребро metadata_property:
                        // `from_path` — каноническое имя свойства (как в формате
                        // Конфигуратора), `to_object` — цель из XML. Значение не в
                        // форме ссылки (пусто, скаляр, идентификатор) ребра не даёт.
                        T::PropertyRef => {
                            if let Some(target) = metadata_reference(&txt) {
                                edges.push(DataLinkEdge {
                                    from_path: PROPERTY_REF_MAIN_DCS.to_string(),
                                    to_object: target.to_string(),
                                    link_kind: "metadata_property",
                                    is_composite: false,
                                    is_universal: false,
                                });
                            }
                        }
                        T::ValueType => {
                            if !txt.is_empty() {
                                obj_types.push(edt_type_to_cfg(&txt));
                            }
                        }
                        T::None => {}
                    }
                    tt = T::None;
                }
                depth = depth.saturating_sub(1);
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                if local == "standardAttributes" {
                    in_std = false;
                    buf.clear();
                    continue;
                }
                if in_std {
                    buf.clear();
                    continue;
                }
                match local {
                    "attributes" | "dimensions" | "resources" | "addressingAttributes" => {
                        if let Some(fb) = field.take() {
                            if let Some(name) = fb.name.filter(|n| !n.is_empty()) {
                                // Классифицируем каждый ссылочный тип в цель ребра.
                                let refs: Vec<(String, bool)> =
                                    fb.types.iter().filter_map(|t| classify_type(t)).collect();
                                let is_composite = refs.len() > 1;
                                let (from_path, link_kind): (String, &'static str) = match fb.kind {
                                    FieldKind::TabAttr => (
                                        match &cur_tab_name {
                                            Some(tn) => format!("{}.{}", tn, name),
                                            None => name.clone(),
                                        },
                                        "tabular_attr",
                                    ),
                                    FieldKind::Dimension => (name.clone(), "register_dim"),
                                    FieldKind::AddressingAttribute => {
                                        (name.clone(), "addressing_attr")
                                    }
                                    _ => (name.clone(), "attr"),
                                };
                                for (to_object, is_universal) in refs {
                                    edges.push(DataLinkEdge {
                                        from_path: from_path.clone(),
                                        to_object,
                                        link_kind,
                                        is_composite,
                                        is_universal,
                                    });
                                }
                            }
                        }
                        in_type = false;
                    }
                    "tabularSections" => {
                        in_tabular = false;
                        cur_tab_name = None;
                        expecting_tab_name = false;
                    }
                    "type" => {
                        in_type = false;
                        if in_obj_type && field.is_none() {
                            in_obj_type = false;
                            edges.extend(value_type_edges(&obj_types));
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(_)) => {
                tt = T::None;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(anyhow::anyhow!("mdo data_links: {}", e)),
            _ => {}
        }
        buf.clear();
    }
    Ok(edges)
}

/// Лёгкий парс шапки `.mdo`: meta_type (корневой тег `mdclass:<Тип>`), имя
/// объекта (`<name>` — прямой ребёнок корня) и синоним (`<synonym><value>` ru).
/// Возвращает `None`, если корневой тег/имя не распознаны.
pub fn parse_mdo_header(content: &str) -> Option<(String, String, Option<String>)> {
    parse_mdo_header_labels(content).map(|(mt, nm, syn, _)| (mt, nm, syn))
}

/// Шапка `.mdo` вместе с подписями синонима по языкам (#123). EDT пишет каждый
/// язык отдельным `<synonym><key>…</key><value>…</value></synonym>`. Основной
/// синоним остаётся прежним — первое непустое значение, подписи собираются
/// попутно в том же чтении.
pub fn parse_mdo_header_labels(
    content: &str,
) -> Option<(
    String,
    String,
    Option<String>,
    crate::xml::object_attributes::SynonymLabels,
)> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut depth = 0i32;
    let mut meta_type: Option<String> = None;
    let mut name: Option<String> = None;
    let mut synonym: Option<String> = None;

    let mut labels = crate::xml::object_attributes::SynonymLabels::new();

    let mut want_name = false; // ждём текст прямого <name> объекта (depth 2)
    let mut in_obj_synonym = false; // внутри прямого <synonym> объекта
    let mut want_syn_key = false;
    let mut want_syn_value = false;
    let mut syn_key: Option<String> = None;
    let mut syn_value: Option<String> = None;
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                // Корневой тег mdclass:<Тип> на depth 1 — это meta_type.
                if depth == 1 {
                    meta_type = Some(local.to_owned());
                } else if depth == 2 {
                    // Состав объекта начался — шапка позади, дальше не нужно.
                    if matches!(
                        local,
                        "attributes"
                            | "tabularSections"
                            | "dimensions"
                            | "resources"
                            | "addressingAttributes"
                            | "enumValues"
                            | "commands"
                            | "forms"
                    ) {
                        break;
                    }
                    if local == "name" && name.is_none() {
                        want_name = true;
                    } else if local == "synonym" {
                        in_obj_synonym = true;
                        syn_key = None;
                        syn_value = None;
                    }
                } else if depth == 3 && in_obj_synonym && local == "key" {
                    want_syn_key = true;
                } else if depth == 3 && in_obj_synonym && local == "value" {
                    want_syn_value = true;
                }
            }
            Ok(Event::Text(t)) => {
                if want_name || want_syn_key || want_syn_value {
                    let txt = t.unescape().unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if want_name || want_syn_key || want_syn_value {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(e)) => {
                let txt = std::mem::take(&mut acc).trim().to_string();
                if want_name {
                    if !txt.is_empty() {
                        name = Some(txt);
                    }
                    want_name = false;
                } else if want_syn_key {
                    syn_key = (!txt.is_empty()).then_some(txt);
                    want_syn_key = false;
                } else if want_syn_value {
                    if !txt.is_empty() {
                        // Основной синоним — как раньше: первое непустое значение.
                        if synonym.is_none() {
                            synonym = Some(txt.clone());
                        }
                        syn_value = Some(txt);
                    }
                    want_syn_value = false;
                }
                let raw = String::from_utf8_lossy(e.name().into_inner());
                if depth == 2 && in_obj_synonym && local_name(&raw) == "synonym" {
                    in_obj_synonym = false;
                    if let (Some(k), Some(v)) = (syn_key.take(), syn_value.take()) {
                        labels.insert(k, v);
                    }
                }
                depth -= 1;
            }
            Ok(Event::Empty(_)) => {
                want_name = false;
                want_syn_key = false;
                want_syn_value = false;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    match (meta_type, name) {
        (Some(mt), Some(nm)) => Some((mt, nm, synonym, labels)),
        _ => None,
    }
}

/// Описание макета объекта из `.mdo` EDT: имя, синоним (ru) и вид макета.
#[derive(Debug, Clone, Default)]
pub struct MdoTemplate {
    pub name: String,
    pub synonym: Option<String>,
    pub template_type: String,
}

/// Разобрать описания макетов объекта из `.mdo` EDT — элементы `<templates>`.
///
/// В отличие от `parse_mdo_header`, который прерывается на первой секции
/// состава, здесь нужен ВЕСЬ файл: `<templates>` идут вперемешку с прочими
/// секциями. Берём только прямых детей корня (глубина 2), внутри — прямые
/// `<name>`, `<synonym>` и `<templateType>`. Подпись русская, иначе первая
/// непустая. Вид макета EDT по умолчанию не пишет: нет `<templateType>` — значит
/// табличный документ (`SpreadsheetDocument`). Элемент без `<name>` пропускаем.
pub fn parse_mdo_templates(content: &str) -> Vec<MdoTemplate> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out: Vec<MdoTemplate> = Vec::new();

    let mut depth = 0i32;
    let mut in_templates = false;
    let mut in_synonym = false;
    let mut syn_lang = String::new();
    // Подхватываемый текст: 1 — `<name>`, 2 — `<value>` синонима, 3 — `<templateType>`,
    // 4 — `<key>` синонима.
    let mut tt = 0u8;
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                if depth == 2 && local == "templates" {
                    in_templates = true;
                    out.push(MdoTemplate {
                        template_type: "SpreadsheetDocument".to_string(),
                        ..Default::default()
                    });
                } else if in_templates && depth == 3 {
                    match local {
                        "name" => tt = 1,
                        "synonym" => {
                            in_synonym = true;
                            syn_lang.clear();
                        }
                        "templateType" => tt = 3,
                        _ => {}
                    }
                } else if in_templates && depth == 4 && in_synonym {
                    match local {
                        "key" => tt = 4,
                        "value" => tt = 2,
                        _ => {}
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if tt != 0 {
                    let txt = t.unescape().unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if tt != 0 {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(e)) => {
                if tt != 0 {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    if let Some(cur) = out.last_mut() {
                        match tt {
                            1 if !txt.is_empty() && cur.name.is_empty() => cur.name = txt,
                            2 if !txt.is_empty() && (cur.synonym.is_none() || syn_lang == "ru") => {
                                cur.synonym = Some(txt)
                            }
                            3 if !txt.is_empty() => cur.template_type = txt,
                            4 => syn_lang = txt,
                            _ => {}
                        }
                    }
                    tt = 0;
                }
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                if depth == 2 && local == "templates" {
                    in_templates = false;
                }
                if local == "synonym" {
                    in_synonym = false;
                }
                // Пустой элемент (`<name></name>`) не должен оставить ждущий
                // текст флаг: иначе значение подхватит первый же чужой текст.
                if matches!(local, "name" | "value" | "templateType") {
                    tt = 0;
                }
                depth -= 1;
            }
            Ok(Event::Empty(_)) => {
                tt = 0;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    out.retain(|t| !t.name.is_empty());
    out
}

/// Разобрать обработчики событий формы из EDT `Form.form`.
/// Form-level и element-level обработчики записаны единообразно:
/// `<handlers><event>OnCreateAtServer</event><name>ПриСозданииНаСервере</name></handlers>`,
/// где `event` — англ. имя события платформы, `name` — имя процедуры-обработчика
/// в модуле формы. Возвращает пары `(event, handler)`; `event` приводится к
/// русскому имени через `event_to_russian` — чтобы совпадать с форматом
/// Конфигуратора (где события формы по-русски).
///
/// Команды формы разбираются из отдельной секции `<formCommands>`: имя команды —
/// прямой дочерний `<name>`, процедура-обработчик — `<action><handler><name>`.
/// Это третий вид привязки (`kind = "command"`), и он не событие: команду видно
/// в интерфейсе как кнопку. Одиночный `<action>` вне `<formCommands>` (действие
/// элемента) по-прежнему не берётся — процедуры в модуле формы у него может и
/// не быть.
pub fn parse_mdo_form_handlers(content: &str) -> Vec<FormHandler> {
    // Словарь именно событий ФОРМ — общий с форматом Конфигуратора, чтобы
    // одна и та же форма в двух выгрузках давала одинаковые имена событий.
    use super::forms::form_event_to_russian;

    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut out: Vec<FormHandler> = Vec::new();
    let mut buf = Vec::new();

    let mut in_handlers = false;
    let mut cur_event: Option<String> = None;
    let mut cur_name: Option<String> = None;
    // Команды формы в EDT лежат отдельной секцией: `<formCommands>` с прямым
    // `<name>` (имя команды, оно же видно на кнопке) и
    // `<action><handler><name>` (процедура-обработчик). Раскладка отличается от
    // Конфигуратора, где команда — `<Command name=…><Action>Процедура</Action>`,
    // поэтому разбор свой, а результат — тот же: привязка с `kind = "command"`.
    let mut in_form_commands = false;
    let mut commands_depth = 0usize;
    let mut in_action = false;
    let mut cur_command: Option<String> = None;
    // У команды, которую дополняет расширение, обработчиков бывает несколько.
    let mut command_handlers: Vec<String> = Vec::new();
    // 0 — нет; 1 — ждём текст <event>; 2 — ждём текст <name> обработчика;
    // 3 — ждём текст <name> элемента формы; 4 — ждём текст <name> команды формы;
    // 5 — ждём текст <name> процедуры-обработчика команды.
    let mut tt = 0u8;
    // Элементы формы вложены друг в друга тегами <items>; имя элемента —
    // прямой дочерний <name>. Владелец обработчика — ближайший открытый
    // <items>; пусто — обработчик самой формы (его <handlers> лежат в корне).
    let mut depth = 0usize;
    let mut items_stack: Vec<(usize, Option<String>)> = Vec::new();
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                depth += 1;
                match local {
                    "items" => items_stack.push((depth, None)),
                    "handlers" if !in_action => {
                        in_handlers = true;
                        cur_event = None;
                        cur_name = None;
                    }
                    "formCommands" => {
                        in_form_commands = true;
                        commands_depth = depth;
                        cur_command = None;
                        command_handlers.clear();
                    }
                    "action" if in_form_commands => in_action = true,
                    "event" if in_handlers => tt = 1,
                    "name" if in_handlers => tt = 2,
                    // Имя команды формы: прямой дочерний <name> у <formCommands>.
                    "name" if in_form_commands && depth == commands_depth + 1 => tt = 4,
                    // Процедура-обработчик команды: <action><handler><name>, а в форме
                    // расширения — <action><handlers><name> на каждый вид вызова.
                    "name" if in_action => tt = 5,
                    // Имя элемента формы: <name> прямо внутри своего <items>.
                    // Вложенные <name> подсказки и контекстного меню лежат
                    // глубже и под это условие не подходят.
                    "name" => {
                        if let Some((item_depth, item_name)) = items_stack.last() {
                            if *item_depth + 1 == depth && item_name.is_none() {
                                tt = 3;
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(t)) => {
                if tt != 0 {
                    let txt = t.unescape().unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if tt != 0 {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(e)) => {
                if tt != 0 {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    if tt == 1 && !txt.is_empty() {
                        cur_event = Some(txt);
                    } else if tt == 2 && !txt.is_empty() {
                        cur_name = Some(txt);
                    } else if tt == 3 && !txt.is_empty() {
                        if let Some((_, item_name)) = items_stack.last_mut() {
                            *item_name = Some(txt);
                        }
                    } else if tt == 4 && !txt.is_empty() {
                        cur_command = Some(txt);
                    } else if tt == 5 && !txt.is_empty() {
                        command_handlers.push(txt);
                    }
                    tt = 0;
                }
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                if local == "handlers" && !in_action {
                    if let (Some(ev), Some(nm)) = (cur_event.take(), cur_name.take()) {
                        let element = items_stack
                            .last()
                            .and_then(|(_, item_name)| item_name.clone());
                        out.push(FormHandler {
                            event: form_event_to_russian(&ev).to_string(),
                            handler: nm,
                            element,
                            // Секция <handlers> — это события формы; команды
                            // разбираются отдельно, из <formCommands>.
                            kind: "event",
                        });
                    }
                    in_handlers = false;
                }
                if local == "action" {
                    in_action = false;
                }
                if local == "formCommands" {
                    // Команда без обработчика (например, действие — открытие
                    // формы) привязки не даёт: выдумывать процедуру нельзя.
                    if let Some(cmd) = cur_command.take() {
                        out.extend(command_handlers.drain(..).map(|handler| FormHandler {
                            event: cmd.clone(),
                            handler,
                            element: None,
                            kind: "command",
                        }));
                    }
                    in_form_commands = false;
                }
                if local == "items" {
                    items_stack.pop();
                }
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Empty(_)) => {
                tt = 0;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

/// Разобрать `.mdo` подписки на событие (EventSubscriptions/<Имя>/<Имя>.mdo).
/// `event` нормализуется к русскому виду (как у формата Конфигуратора),
/// `handler` (`CommonModule.Модуль.Процедура`) режется по последней точке на
/// модуль и процедуру, `sources` — типы источников с приставкой `cfg:`, как в
/// выгрузке Конфигуратора (`cfg:DocumentObject.X`).
/// Возвращает `None`, если нет name, а у своей подписки — ещё и event/handler.
/// Подписка, заимствованная расширением (`<objectBelonging>Adopted`), их не
/// несёт — как и в формате Конфигуратора, они остаются пустыми.
pub fn parse_mdo_event_subscription(content: &str) -> Option<EventSubscription> {
    use super::event_subscriptions::event_to_russian;

    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut depth = 0i32;
    let mut name: Option<String> = None;
    let mut event: Option<String> = None;
    let mut handler: Option<String> = None;
    let mut sources: Vec<String> = Vec::new();
    let mut belonging: Option<String> = None;
    let mut in_source = false;
    // 0 нет; 1 name; 2 event; 3 handler; 4 types(source); 5 objectBelonging.
    let mut tt = 0u8;
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                if depth == 2 {
                    match local {
                        "name" if name.is_none() => tt = 1,
                        "event" => tt = 2,
                        "handler" => tt = 3,
                        "objectBelonging" => tt = 5,
                        "source" => in_source = true,
                        _ => {}
                    }
                } else if in_source && local == "types" {
                    tt = 4;
                }
            }
            Ok(Event::Text(t)) => {
                if tt != 0 {
                    let txt = t.unescape().unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if tt != 0 {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(e)) => {
                if tt != 0 {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    if !txt.is_empty() {
                        match tt {
                            1 => name = Some(txt),
                            2 => event = Some(txt),
                            3 => handler = Some(txt),
                            4 => sources.push(format!("cfg:{txt}")),
                            5 => belonging = Some(txt),
                            _ => {}
                        }
                    }
                    tt = 0;
                }
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                if local == "source" {
                    in_source = false;
                }
                depth -= 1;
            }
            Ok(Event::Empty(_)) => {
                tt = 0;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    let name = name?;
    let adopted = belonging.as_deref() == Some("Adopted");
    let (ev, h) = match (event, handler) {
        (Some(ev), Some(h)) => (ev, h),
        (ev, h) if adopted => (ev.unwrap_or_default(), h.unwrap_or_default()),
        _ => return None,
    };
    let (module, proc_) = match h.rfind('.') {
        Some(i) => (h[..i].to_string(), h[i + 1..].to_string()),
        None => (String::new(), h),
    };
    Some(EventSubscription {
        name,
        event: event_to_russian(&ev).to_string(),
        handler_module: module,
        handler_proc: proc_,
        sources,
        type_sets: Vec::new(),
        source_warnings: Vec::new(),
        adopted,
    })
}

/// Определить, является ли репо проектом 1C:EDT, и вернуть корень с папками
/// типов (`src/`, где лежат `Catalogs/`, `Documents/` и т.д.) основного
/// проекта — первого из [`detect_edt_srcs`].
/// Признак EDT: файл `<...>/Configuration/Configuration.mdo`.
pub fn detect_edt_src(repo_root: &Path) -> Option<PathBuf> {
    detect_edt_srcs(repo_root).into_iter().next()
}

/// Является ли проект EDT с корнем `src` расширением конфигурации: в его
/// `Configuration/Configuration.mdo` есть назначение или префикс расширения.
pub fn edt_src_is_extension(src: &Path) -> bool {
    crate::xml::read_text(src.join("Configuration").join("Configuration.mdo")).is_ok_and(|text| {
        text.contains("<configurationExtensionPurpose") || text.contains("<namePrefix")
    })
}

/// Лежит ли проект в каталоге расширений (`extensions`/`cfe` в пути от корня
/// репозитория) — тот же признак, что у корней формата Конфигуратора.
pub fn edt_src_in_extension_dir(repo_root: &Path, src: &Path) -> bool {
    src.strip_prefix(repo_root)
        .unwrap_or(src)
        .components()
        .any(|c| {
            c.as_os_str().to_str().is_some_and(|s| {
                s.eq_ignore_ascii_case("extensions") || s.eq_ignore_ascii_case("cfe")
            })
        })
}

/// Корни всех проектов EDT репозитория (issue #137). Порядок задан и не
/// зависит от порядка обхода каталогов: сначала основные конфигурации, затем
/// расширения (владелец различается по `Configuration.mdo`, а без признаков в
/// нём — по каталогу `extensions`/`cfe` в пути, как у корней формата
/// Конфигуратора), внутри группы — менее глубокий путь, затем по имени. Первая
/// запись выигрывает при совпадении полных имён объектов, поэтому объект основы
/// не перекрывается заимствованным в расширении.
pub fn detect_edt_srcs(repo_root: &Path) -> Vec<PathBuf> {
    order_edt_srcs(repo_root, edt_src_candidates(repo_root))
}

/// Упорядочить найденные корни проектов EDT по правилу [`detect_edt_srcs`].
/// Нужен отдельно: полный проход знает корни любой глубины по своему обходу
/// дерева, а быстрый поиск маркера ограничен глубиной.
pub fn order_edt_srcs(repo_root: &Path, mut found: Vec<PathBuf>) -> Vec<PathBuf> {
    found.sort();
    found.dedup();
    let in_extension_dir = |src: &Path| edt_src_in_extension_dir(repo_root, src);
    let mut keyed: Vec<(bool, usize, PathBuf)> = found
        .into_iter()
        .map(|src| {
            (
                edt_src_is_extension(&src) || in_extension_dir(&src),
                src.components().count(),
                src,
            )
        })
        .collect();
    keyed.sort();
    let bases = keyed.iter().filter(|(ext, _, _)| !ext).count();
    if bases > 1 {
        tracing::warn!(
            "edt: в {} несколько основных конфигураций ({}); при совпадении имён объектов \
             приоритет у {}",
            repo_root.display(),
            keyed
                .iter()
                .filter(|(ext, _, _)| !ext)
                .map(|(_, _, p)| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            keyed[0].2.display()
        );
    }
    keyed.into_iter().map(|(_, _, src)| src).collect()
}

fn edt_src_candidates(repo_root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    const MAX_MARKER_DEPTH: usize = 4;
    const CONFIG_DIR: &str = "Configuration";
    const MARKER: &str = "Configuration.mdo";
    let filter = crate::index_extras::DirFilter::load(repo_root);
    for entry in WalkDir::new(repo_root)
        .max_depth(MAX_MARKER_DEPTH)
        .into_iter()
        .filter_entry(|e| {
            if !e.file_type().is_dir() {
                return e.file_name() == MARKER;
            }
            if !filter.allows(e) {
                return false;
            }
            if e.depth() == MAX_MARKER_DEPTH - 2 {
                // Осталось два уровня. Проверка точных путей позволяет не
                // перебирать содержимое больших каталогов объектов 1С.
                // При наличии кандидата или ошибке проверяем его обычным
                // обходом: он сохраняет регистр, фильтры и порядок выбора.
                return e
                    .path()
                    .join(CONFIG_DIR)
                    .join(MARKER)
                    .try_exists()
                    .unwrap_or(true)
                    || (e.file_name() == CONFIG_DIR
                        && e.path().join(MARKER).try_exists().unwrap_or(true));
            }
            e.depth() < MAX_MARKER_DEPTH - 1 || e.file_name() == CONFIG_DIR
        })
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() && entry.file_name() == MARKER {
            if let Some(cfg_dir) = entry.path().parent() {
                if cfg_dir.file_name().is_some_and(|name| name == CONFIG_DIR) {
                    if let Some(src) = cfg_dir.parent() {
                        out.push(src.to_path_buf());
                    }
                }
            }
        }
    }
    out
}

/// Конфигурационные рёбра из `.mdo`: состав подсистемы и плана обмена, цели
/// определяемого типа, расположение и состав функциональной опции.
///
/// В формате Конфигуратора каждый вид лежит в своём файле (`Subsystems/**.xml`,
/// `ExchangePlans/<X>/Ext/Content.xml`, `DefinedTypes/<X>.xml`,
/// `FunctionalOptions/<X>.xml`), и их читает `index_metadata_refs`. В EDT всё
/// это — теги внутри самого `.mdo` объекта, поэтому разбор идёт тем же проходом,
/// что и остальная шапка: повторное чтение файла не нужно.
///
/// Возвращает кортежи `(link_kind, to_object, from_path, is_composite,
/// is_universal)` — ровно те поля `data_links`, что заполняет формат
/// Конфигуратора.
pub fn parse_mdo_config_refs(
    meta_type: &str,
    content: &str,
) -> Vec<(&'static str, String, String, bool, bool)> {
    #[derive(Clone, Copy, PartialEq)]
    enum Want {
        None,
        SubsystemContent,
        ExchangeContent,
        DefinedType,
        FoLocation,
        FoContent,
    }

    // Виды, у которых конфигурационных рёбер не бывает, отсекаем сразу:
    // проход по XML ради заведомо пустого результата не нужен.
    if !matches!(
        meta_type,
        "Subsystem" | "ExchangePlan" | "DefinedType" | "FunctionalOption"
    ) {
        return Vec::new();
    }

    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut depth = 0i32;
    let mut want = Want::None;
    let mut in_content = false; // <content> плана обмена (обёртка над <mdObject>)
    let mut in_type = false; // <type> определяемого типа (обёртка над <types>)
    let mut raw_types: Vec<String> = Vec::new();
    let mut out: Vec<(&'static str, String, String, bool, bool)> = Vec::new();
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                match (meta_type, depth, local) {
                    ("Subsystem", 2, "content") => want = Want::SubsystemContent,
                    ("ExchangePlan", 2, "content") => in_content = true,
                    ("ExchangePlan", 3, "mdObject") if in_content => want = Want::ExchangeContent,
                    ("DefinedType", 2, "type") => in_type = true,
                    ("DefinedType", 3, "types") if in_type => want = Want::DefinedType,
                    ("FunctionalOption", 2, "location") => want = Want::FoLocation,
                    ("FunctionalOption", 2, "content") => want = Want::FoContent,
                    _ => {}
                }
            }
            Ok(Event::Text(t)) => {
                if want != Want::None {
                    let txt = t.unescape().unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if want != Want::None {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(e)) => {
                if want != Want::None {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    if !txt.is_empty() {
                        match want {
                            Want::SubsystemContent => {
                                out.push(("subsystem_content", txt, String::new(), false, false))
                            }
                            Want::ExchangeContent => out.push((
                                "exchange_plan_content",
                                txt,
                                String::new(),
                                false,
                                false,
                            )),
                            Want::FoContent => out.push((
                                "functional_option_content",
                                txt,
                                String::new(),
                                false,
                                false,
                            )),
                            Want::FoLocation => {
                                // Формат `<MetaType>.<Name>[.<...>]`: объект — первые
                                // два сегмента, сырое значение уходит в `from_path`
                                // (как в формате Конфигуратора).
                                let mut it = txt.splitn(3, '.');
                                if let (Some(kind), Some(name)) = (it.next(), it.next()) {
                                    if !kind.is_empty() && !name.is_empty() {
                                        out.push((
                                            "functional_option_location",
                                            format!("{}.{}", kind, name),
                                            txt,
                                            false,
                                            false,
                                        ));
                                    }
                                }
                            }
                            Want::DefinedType => raw_types.push(txt),
                            Want::None => {}
                        }
                    }
                    want = Want::None;
                }
                let raw = String::from_utf8_lossy(e.name().into_inner());
                match local_name(&raw) {
                    "content" => in_content = false,
                    "type" => in_type = false,
                    _ => {}
                }
                depth -= 1;
            }
            Ok(Event::Empty(_)) => {
                want = Want::None;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    if !raw_types.is_empty() {
        // Типы в EDT записаны без префикса `cfg:` — приводим к нотации
        // Конфигуратора, чтобы работал общий `classify_content_type`.
        let mut targets: Vec<(String, bool)> = raw_types
            .iter()
            .filter_map(|t| {
                // `CatalogObject.X` и подобные типы `edt_type_to_cfg` не помечает.
                classify_content_type(&edt_type_to_cfg(t))
                    .or_else(|| classify_content_type(&format!("cfg:{}", t.trim())))
            })
            .collect();
        targets.sort();
        targets.dedup();
        let is_composite = targets.len() > 1;
        for (to_object, is_universal) in targets {
            out.push((
                "defined_type_content",
                to_object,
                String::new(),
                is_composite,
                is_universal,
            ));
        }
    }

    out
}

/// Идентификатор самого объекта: атрибут `uuid` корневого тега `.mdo`.
pub fn parse_mdo_root_uuid(content: &str) -> Option<String> {
    let mut reader = Reader::from_str(content);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                for attr in e.attributes().filter_map(|a| a.ok()) {
                    if local_name(&String::from_utf8_lossy(attr.key.as_ref())) == "uuid" {
                        let v = String::from_utf8_lossy(attr.value.as_ref()).into_owned();
                        return if v.is_empty() { None } else { Some(v) };
                    }
                }
                return None;
            }
            Ok(Event::Eof) => return None,
            Err(_) => return None,
            _ => {}
        }
    }
}

/// Идентификатор вложенного элемента объекта — формы или команды.
///
/// В EDT они описаны внутри `.mdo` владельца: `<forms uuid="…"><name>X</name>`
/// и `<commands uuid="…"><name>X</name>`. Собственного идентификатора у файла
/// формы (`Form.form`) нет вовсе, поэтому для перечня модулей его берут отсюда.
pub fn parse_mdo_child_uuid(content: &str, container: &str, child_name: &str) -> Option<String> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();

    let mut depth = 0i32;
    let mut current: Option<String> = None; // uuid открытого контейнера
    let mut want_name = false;
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                if depth == 2 && local == container {
                    current = e
                        .attributes()
                        .filter_map(|a| a.ok())
                        .find(|a| local_name(&String::from_utf8_lossy(a.key.as_ref())) == "uuid")
                        .map(|a| String::from_utf8_lossy(a.value.as_ref()).into_owned());
                } else if depth == 3 && local == "name" && current.is_some() {
                    want_name = true;
                }
            }
            Ok(Event::Text(t)) => {
                if want_name {
                    let txt = t.unescape().unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if want_name {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(e)) => {
                if want_name {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    if txt == child_name {
                        if let Some(u) = current.take() {
                            if !u.is_empty() {
                                return Some(u);
                            }
                        }
                    }
                    want_name = false;
                }
                let raw = String::from_utf8_lossy(e.name().into_inner());
                if depth == 2 && local_name(&raw) == container {
                    current = None;
                }
                depth -= 1;
            }
            Ok(Event::Empty(_)) => {
                want_name = false;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edt_detection_checks_marker_parent_and_depth() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        for dir in [
            "proj/src/Other",
            "proj/wrong/configuration",
            "proj/too/deep/Configuration",
        ] {
            let path = repo.join(dir);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("Configuration.mdo"), "").unwrap();
        }
        assert_eq!(detect_edt_src(repo), None);

        let src = repo.join("proj/src");
        let dir = src.join("Configuration");
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("Configuration.mdo");
        std::fs::write(&marker, "").unwrap();
        assert_eq!(detect_edt_src(repo), Some(src));

        let shallower = repo.join("proj/Configuration");
        std::fs::create_dir_all(&shallower).unwrap();
        let moved_marker = shallower.join("Configuration.mdo");
        std::fs::rename(marker, &moved_marker).unwrap();
        assert_eq!(detect_edt_src(repo), Some(repo.join("proj")));
        std::fs::remove_file(moved_marker).unwrap();
        assert_eq!(detect_edt_src(repo), None);
    }

    const CATALOG_MDO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Catalog xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:core="http://g5.1c.ru/v8/dt/mcore" xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="cf336ad9">
  <name>АвансовыйОтчетПрисоединенныеФайлы</name>
  <synonym><key>ru</key><value>Присоединенные файлы</value></synonym>
  <standardAttributes>
    <name>Description</name>
    <synonym><key>ru</key><value>Имя файла</value></synonym>
  </standardAttributes>
  <attributes uuid="301fe396">
    <name>Автор</name>
    <synonym><key>ru</key><value>Автор</value></synonym>
    <type>
      <types>CatalogRef.ВнешниеПользователи</types>
      <types>CatalogRef.Пользователи</types>
    </type>
    <toolTip><key>ru</key><value>Пользователь, который добавил файл</value></toolTip>
    <fillChecking>ShowError</fillChecking>
  </attributes>
  <attributes uuid="6f5bef20">
    <name>ДатаСоздания</name>
    <type><types>Date</types></type>
  </attributes>
</mdclass:Catalog>"#;

    #[test]
    fn header_extracts_meta_type_name_synonym() {
        let h = parse_mdo_header(CATALOG_MDO).unwrap();
        assert_eq!(h.0, "Catalog");
        assert_eq!(h.1, "АвансовыйОтчетПрисоединенныеФайлы");
        assert_eq!(h.2.as_deref(), Some("Присоединенные файлы"));
    }

    /// Именованная и числовая XML-сущности делят значение на части; шапка
    /// должна собрать их в один синоним без потери пробелов и символов.
    #[test]
    fn сущности_в_синониме_mdo_сохраняются() {
        let xml = r#"<mdclass:Catalog xmlns:mdclass="m">
          <name>Партнёры</name>
          <synonym><key>ru</key><value>Отдел &amp; Партнёры &#1040;</value></synonym>
        </mdclass:Catalog>"#;
        let header = parse_mdo_header(xml).unwrap();
        assert_eq!(header.2.as_deref(), Some("Отдел & Партнёры А"));
    }

    /// #123: EDT пишет каждый язык отдельным `<synonym>`. Подписи собираются все,
    /// основной синоним остаётся прежним — первое непустое значение, даже если
    /// первым идёт не ru. Синонимы реквизитов в подписи объекта не попадают.
    #[test]
    fn header_labels_collect_every_language() {
        let xml = r#"<mdclass:CommonModule xmlns:mdclass="m">
          <name>ПодключаемоеОборудованиеРМКПовтИсп</name>
          <synonym><key>en</key><value>TM peripherals</value></synonym>
          <synonym><key>ru</key><value>Подключаемое оборудование &amp; РМК</value></synonym>
          <synonym><key>kk</key><value></value></synonym>
          <attributes><name>А</name><synonym><key>de</key><value>Attr</value></synonym></attributes>
        </mdclass:CommonModule>"#;
        let (mt, name, syn, labels) = parse_mdo_header_labels(xml).unwrap();
        assert_eq!(mt, "CommonModule");
        assert_eq!(name, "ПодключаемоеОборудованиеРМКПовтИсп");
        assert_eq!(syn.as_deref(), Some("TM peripherals"));
        assert_eq!(parse_mdo_header(xml).unwrap().2, syn);
        assert_eq!(
            crate::xml::object_attributes::synonyms_json(&labels).as_deref(),
            Some(r#"{"en":"TM peripherals","ru":"Подключаемое оборудование & РМК"}"#)
        );
        // Прежняя выборка основного синонима сохранена на эталонном описании.
        let (_, _, syn, labels) = parse_mdo_header_labels(CATALOG_MDO).unwrap();
        assert_eq!(syn.as_deref(), Some("Присоединенные файлы"));
        assert_eq!(labels.len(), 1);
    }

    #[test]
    fn structure_skips_standard_attrs_and_reads_user_attrs() {
        let s = parse_mdo_structure_xml(CATALOG_MDO).unwrap();
        assert_eq!(s.attributes.len(), 2);
        assert_eq!(s.attributes[0].name, "Автор");
        // Составной ссылочный тип → русская нотация через " | ".
        assert_eq!(
            s.attributes[0].type_str,
            "СправочникСсылка.ВнешниеПользователи | СправочникСсылка.Пользователи"
        );
        assert_eq!(s.attributes[0].synonym.as_deref(), Some("Автор"));
        assert!(s.attributes[0].required);
        assert_eq!(s.attributes[1].name, "ДатаСоздания");
        assert_eq!(s.attributes[1].type_str, "Дата");
        // standardAttributes (Description) НЕ попадает в пользовательские реквизиты.
        assert!(!s.attributes.iter().any(|f| f.name == "Description"));
    }

    #[test]
    fn datalinks_emit_referential_edges_composite() {
        let edges = parse_mdo_datalinks_xml(CATALOG_MDO).unwrap();
        // Автор → 2 ссылочных ребра (составной), ДатаСоздания (Date) — не ссылка.
        assert_eq!(edges.len(), 2);
        assert!(edges
            .iter()
            .all(|e| e.from_path == "Автор" && e.link_kind == "attr" && e.is_composite));
        assert!(edges
            .iter()
            .any(|e| e.to_object == "Catalog.ВнешниеПользователи"));
        assert!(edges.iter().any(|e| e.to_object == "Catalog.Пользователи"));
    }

    const DOC_MDO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Document xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="abc">
  <name>АвансовыйОтчет</name>
  <synonym><key>ru</key><value>Авансовый отчёт</value></synonym>
  <posting>Allow</posting>
  <registerRecordsDeletion>AutoDeleteOff</registerRecordsDeletion>
  <registerRecords>AccumulationRegister.ПрочиеРасчеты</registerRecords>
  <registerRecords>AccountingRegister.Хозрасчетный</registerRecords>
  <attributes uuid="1"><name>Организация</name><type><types>CatalogRef.Организации</types></type></attributes>
  <tabularSections uuid="2">
    <name>Товары</name>
    <synonym><key>en</key><value>Goods</value></synonym>
    <synonym><key>ru</key><value>Товары и услуги</value></synonym>
    <synonym><key>de</key><value>Waren</value></synonym>
    <attributes uuid="3"><name>Номенклатура</name><type><types>CatalogRef.Номенклатура</types></type></attributes>
  </tabularSections>
</mdclass:Document>"#;

    #[test]
    fn document_posting_recorder_and_tabular() {
        let s = parse_mdo_structure_xml(DOC_MDO).unwrap();
        assert_eq!(s.attributes.len(), 1);
        assert_eq!(s.attributes[0].name, "Организация");
        assert_eq!(s.tabular_sections.len(), 1);
        assert_eq!(s.tabular_sections[0].name, "Товары");
        assert_eq!(s.tabular_sections[0].attributes[0].name, "Номенклатура");
        // Подпись табличной части (#213): своя, русская, реквизиту не достаётся.
        assert_eq!(
            s.to_json()["tabular_sections"][0]["synonym"],
            "Товары и услуги"
        );
        assert_eq!(s.tabular_sections[0].attributes[0].synonym, None);
        // Свойства проведения.
        assert!(s
            .posting
            .iter()
            .any(|(k, v)| k == "Posting" && v == "Allow"));
        assert!(s
            .posting
            .iter()
            .any(|(k, v)| k == "RegisterRecordsDeletion" && v == "AutoDeleteOff"));

        let edges = parse_mdo_datalinks_xml(DOC_MDO).unwrap();
        // recorder: 2 регистра; attr: Организация; tabular_attr: Товары.Номенклатура.
        let rec: Vec<_> = edges.iter().filter(|e| e.link_kind == "recorder").collect();
        assert_eq!(rec.len(), 2);
        assert!(rec
            .iter()
            .any(|e| e.to_object == "AccumulationRegister.ПрочиеРасчеты"));
        assert!(edges
            .iter()
            .any(|e| e.link_kind == "attr" && e.to_object == "Catalog.Организации"));
        assert!(edges.iter().any(|e| e.link_kind == "tabular_attr"
            && e.from_path == "Товары.Номенклатура"
            && e.to_object == "Catalog.Номенклатура"));
    }

    const REGISTER_MDO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:AccumulationRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="r">
  <name>ТоварыНаСкладах</name>
  <registerType>Balance</registerType>
  <resources uuid="r1"><name>Количество</name><type><types>Number</types></type></resources>
  <dimensions uuid="d1"><name>Склад</name><type><types>CatalogRef.Склады</types></type></dimensions>
  <dimensions uuid="d2"><name>Номенклатура</name><type><types>CatalogRef.Номенклатура</types></type></dimensions>
</mdclass:AccumulationRegister>"#;

    #[test]
    fn register_dimensions_resources_and_dim_links() {
        let s = parse_mdo_structure_xml(REGISTER_MDO).unwrap();
        assert_eq!(s.dimensions.len(), 2);
        assert_eq!(s.resources.len(), 1);
        assert_eq!(s.resources[0].type_str, "Число");
        assert!(s
            .properties
            .iter()
            .any(|(k, v)| k == "RegisterType" && v == "Balance"));

        let edges = parse_mdo_datalinks_xml(REGISTER_MDO).unwrap();
        // Оба измерения ссылочные → register_dim; ресурс (Число) — не ссылка.
        assert_eq!(edges.len(), 2);
        assert!(edges.iter().all(|e| e.link_kind == "register_dim"));
        assert!(edges.iter().any(|e| e.to_object == "Catalog.Склады"));
    }

    const ENUM_MDO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Enum xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="e">
  <name>ВидыЦен</name>
  <enumValues uuid="e1"><name>Оптовая</name><synonym><key>ru</key><value>Оптовая цена</value></synonym></enumValues>
  <enumValues uuid="e2"><name>Розничная</name></enumValues>
</mdclass:Enum>"#;

    #[test]
    fn resources_and_owners_give_edges() {
        // Ресурсы регистров и владельцы подчинённых справочников в рёбра не
        // попадали вовсе: в сборщике связей были только реквизиты, табличные
        // части и измерения (E-9).
        let reg = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:InformationRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="r">
  <name>СведенияОСотрудниках</name>
  <resources uuid="r1"><name>Организация</name><type><types>CatalogRef.Организации</types></type></resources>
  <resources uuid="r2"><name>Сумма</name><type><types>Number</types></type></resources>
  <dimensions uuid="d1"><name>Сотрудник</name><type><types>CatalogRef.Сотрудники</types></type></dimensions>
</mdclass:InformationRegister>"#;
        let edges = parse_mdo_datalinks_xml(reg).unwrap();
        assert!(
            edges.iter().any(|e| e.link_kind == "attr"
                && e.from_path == "Организация"
                && e.to_object == "Catalog.Организации"),
            "ссылочный ресурс регистра обязан давать ребро, получено: {edges:?}"
        );
        assert!(edges.iter().any(|e| e.link_kind == "register_dim"));
        // Ресурс нессылочного типа ребра не даёт.
        assert_eq!(edges.len(), 2);

        let cat = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="c">
  <name>БанковскиеСчета</name>
  <owners>Catalog.Контрагенты</owners>
  <owners>Catalog.Организации</owners>
</mdclass:Catalog>"#;
        let edges = parse_mdo_datalinks_xml(cat).unwrap();
        let owners: Vec<&str> = edges
            .iter()
            .filter(|e| e.link_kind == "owner")
            .map(|e| e.to_object.as_str())
            .collect();
        assert_eq!(owners, vec!["Catalog.Контрагенты", "Catalog.Организации"]);
    }

    /// Свойство-ссылка шапки в EDT (`<mainDataCompositionSchema>`) даёт то же
    /// ребро `metadata_property`, что и `<MainDataCompositionSchema>` формата
    /// Конфигуратора, — с каноническим `from_path`, чтобы графы двух форматов
    /// не расходились. Пустое свойство ребра не даёт.
    #[test]
    fn main_data_composition_schema_gives_edge() {
        let mdo = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Report xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="r">
  <name>АнализНачисленийИУдержаний</name>
  <mainDataCompositionSchema>Report.АнализНачисленийИУдержаний.Template.ОсновнаяСхемаКомпоновкиДанных</mainDataCompositionSchema>
  <templates uuid="t1"><name>ОсновнаяСхемаКомпоновкиДанных</name></templates>
</mdclass:Report>"#;
        let edges = parse_mdo_datalinks_xml(mdo).unwrap();
        let props: Vec<_> = edges
            .iter()
            .filter(|e| e.link_kind == "metadata_property")
            .collect();
        assert_eq!(props.len(), 1, "одно свойство-ссылка: {:?}", edges);
        assert_eq!(props[0].from_path, "MainDataCompositionSchema");
        assert_eq!(
            props[0].to_object,
            "Report.АнализНачисленийИУдержаний.Template.ОсновнаяСхемаКомпоновкиДанных"
        );

        // Основная схема не задана — EDT пишет свойство пустым элементом.
        let empty = r#"<mdclass:Report xmlns:mdclass="m" uuid="r">
  <name>Отчет</name><mainDataCompositionSchema/></mdclass:Report>"#;
        let e = parse_mdo_datalinks_xml(empty).unwrap();
        assert!(
            e.iter().all(|x| x.link_kind != "metadata_property"),
            "пустое свойство ребра не даёт: {e:?}"
        );
    }

    #[test]
    fn enum_values_and_synonyms() {
        let s = parse_mdo_structure_xml(ENUM_MDO).unwrap();
        assert_eq!(s.enum_values, vec!["Оптовая", "Розничная"]);
        assert_eq!(
            s.enum_synonyms,
            vec![("Оптовая".to_string(), "Оптовая цена".to_string())]
        );
    }

    /// Подпись реквизита, значения перечисления, команды и макета - русская, даже
    /// если первым записан другой язык.
    #[test]
    fn field_synonyms_prefer_russian() {
        let label = "<synonym><key>en</key><value>Price</value></synonym>\
                     <synonym><key>ru</key><value>Цена продажи</value></synonym>\
                     <synonym><key>de</key><value>Preis</value></synonym>";
        let mdo = format!(
            r#"<mdclass:Catalog xmlns:mdclass="m"><name>Товары</name>
            <attributes><name>Цена</name>{label}<toolTip><key>ru</key><value>Подсказка</value></toolTip></attributes>
            <attributes><name>Код</name><synonym><key>en</key><value>Code</value></synonym></attributes>
            <enumValues><name>Оптовая</name>{label}</enumValues>
            <commands><name>Печать</name>{label}</commands>
            <templates><name>Ценник</name>{label}</templates>
            <templates><name>Этикетка</name><synonym><key>en</key><value>Label</value></synonym></templates>
            </mdclass:Catalog>"#
        );
        let s = parse_mdo_structure_xml(&mdo).unwrap();
        let ru = Some("Цена продажи");
        assert_eq!(s.attributes[0].synonym.as_deref(), ru);
        assert_eq!(s.attributes[1].synonym.as_deref(), Some("Code"));
        assert_eq!(s.enum_synonyms[0].1, "Цена продажи");
        assert_eq!(s.commands[0].1.as_deref(), ru);
        let templates = parse_mdo_templates(&mdo);
        assert_eq!(templates[0].synonym.as_deref(), ru);
        assert_eq!(templates[1].synonym.as_deref(), Some("Label"));
    }

    #[test]
    fn task_addressing_attributes() {
        // #143: реквизит адресации — в своей секции; его теги `addressing…` и тип
        // не попадают в свойства и тип значения самой задачи.
        let mdo = r#"<mdclass:Task xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="t">
  <name>ЗадачаИсполнителя</name>
  <mainAddressingAttribute>Task.ЗадачаИсполнителя.AddressingAttribute.Исполнитель</mainAddressingAttribute>
  <attributes uuid="a">
    <name>Автор</name>
    <type><types>CatalogRef.Пользователи</types></type>
  </attributes>
  <addressingAttributes uuid="b">
    <name>Исполнитель</name>
    <synonym><key>ru</key><value>Кому поручено</value></synonym>
    <type><types>CatalogRef.Пользователи</types></type>
    <addressingDimension>InformationRegister.ИсполнителиЗадач.Dimension.Исполнитель</addressingDimension>
  </addressingAttributes>
</mdclass:Task>"#;
        let s = parse_mdo_structure_xml(mdo).unwrap();
        assert_eq!(s.attributes.len(), 1);
        assert_eq!(s.attributes[0].name, "Автор");
        assert_eq!(s.properties.len(), 1, "{:?}", s.properties);
        assert!(s.value_types.is_empty());
        assert_eq!(
            s.to_json()["addressing_attributes"],
            serde_json::json!([{
                "name": "Исполнитель",
                "type": "СправочникСсылка.Пользователи",
                "synonym": "Кому поручено"
            }])
        );
        // #153: оба реквизита дают связь со справочником, вид связи у них разный.
        let mut links: Vec<_> = parse_mdo_datalinks_xml(mdo)
            .unwrap()
            .into_iter()
            .map(|e| (e.link_kind, e.from_path, e.to_object))
            .collect();
        links.sort();
        assert_eq!(
            links,
            [("addressing_attr", "Исполнитель"), ("attr", "Автор")].map(|(kind, from)| (
                kind,
                from.to_string(),
                "Catalog.Пользователи".to_string()
            ))
        );
    }

    #[test]
    fn owners_predefined_and_value_types() {
        // Три секции, которых EDT-разбор раньше не давал вовсе: владельцы
        // подчинённого справочника, предопределённые элементы и тип значения
        // объекта (ПВХ/константа). Раскладка тегов — как в реальной выгрузке.
        let mdo = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:ChartOfCharacteristicTypes xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass">
  <name>ВидыСубконто</name>
  <owners>Catalog.Контрагенты</owners>
  <owners>Catalog.Организации</owners>
  <type>
    <types>CatalogRef.Склады</types>
    <types>DocumentRef.АвансовыйОтчет</types>
  </type>
  <attributes>
    <name>Комментарий</name>
    <type>
      <types>String</types>
    </type>
  </attributes>
  <predefined>
    <items id="a1">
      <name>ОсновнойВид</name>
      <description>Основной вид</description>
      <code xsi:type="core:NumberValue">
        <value>1</value>
      </code>
    </items>
    <items id="a2">
      <name>ПрочийВид</name>
      <description>Прочий вид</description>
      <type>
        <types>CatalogRef.Номенклатура</types>
      </type>
      <content id="a3">
        <name>ВГруппе</name>
        <description>В группе</description>
        <content id="a4">
          <name>ВПодгруппе</name>
        </content>
      </content>
      <childItems id="a5">
        <name>Субсчет</name>
      </childItems>
    </items>
  </predefined>
</mdclass:ChartOfCharacteristicTypes>"#;
        let s = parse_mdo_structure_xml(mdo).unwrap();
        assert_eq!(s.owners, vec!["Catalog.Контрагенты", "Catalog.Организации"]);
        assert_eq!(
            s.predefined,
            [
                "ОсновнойВид",
                "ПрочийВид",
                "ВГруппе",
                "ВПодгруппе",
                "Субсчет"
            ]
        );
        // Только корневой тип значения объекта. Тип предопределённого элемента
        // (CatalogRef.Номенклатура внутри <predefined>) сюда попадать не должен.
        assert_eq!(
            s.value_types,
            vec!["СправочникСсылка.Склады", "ДокументСсылка.АвансовыйОтчет"]
        );
        // Тип значения объекта не смешивается с типом реквизита.
        assert_eq!(s.attributes.len(), 1);
        assert_eq!(s.attributes[0].name, "Комментарий");
        assert_eq!(s.attributes[0].type_str, "Строка");
        // Секции попадают в JSON структуры.
        let js = s.to_json();
        assert!(js.get("owners").is_some());
        assert!(js.get("predefined").is_some());
        assert!(js.get("value_types").is_some());
    }

    #[test]
    fn edt_type_normalization() {
        assert_eq!(edt_type_to_cfg("String"), "xs:string");
        assert_eq!(edt_type_to_cfg("Number"), "xs:decimal");
        assert_eq!(
            edt_type_to_cfg("CatalogRef.Товары"),
            "cfg:CatalogRef.Товары"
        );
        assert_eq!(
            edt_type_to_cfg("DefinedType.Сумма"),
            "cfg:DefinedType.Сумма"
        );
        assert_eq!(edt_type_to_cfg("AnyRef"), "cfg:AnyRef");
    }

    #[test]
    fn form_handlers_extracted_actions_skipped() {
        let form = r#"<?xml version="1.0" encoding="UTF-8"?>
<form:Form xmlns:form="http://g5.1c.ru/v8/dt/form" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <handlers><event>OnCreateAtServer</event><name>ПриСозданииНаСервере</name></handlers>
  <handlers><event>Selection</event><name>СписокВыбор</name></handlers>
  <action xsi:type="form:FormCommandHandlerContainer"><handler>НеБрать</handler></action>
</form:Form>"#;
        let h = parse_mdo_form_handlers(form);
        assert_eq!(h.len(), 2);
        assert!(h.iter().any(|x| x.handler == "ПриСозданииНаСервере"));
        assert!(h.iter().any(|x| x.handler == "СписокВыбор"));
        // Привязка команды (<action><handler>) — не event-обработчик, не берём.
        assert!(!h.iter().any(|x| x.handler == "НеБрать"));
        // Обработчики лежат в корне формы — владельца-элемента у них нет.
        assert!(h.iter().all(|x| x.element.is_none()));
    }

    /// Команда формы в EDT: имя команды — прямой `<name>` у `<formCommands>`,
    /// процедура — `<action><handler><name>`. Платформа зовёт её так же, как
    /// событие, и без этого разбора обработчик кнопки выглядел неиспользуемым.
    #[test]
    fn edt_form_command_action_is_parsed() {
        let form = r#"<?xml version="1.0" encoding="UTF-8"?>
<form:Form xmlns:form="http://g5.1c.ru/v8/dt/form" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <handlers><event>OnCreateAtServer</event><name>ПриСозданииНаСервере</name></handlers>
  <formCommands>
    <name>ЗаполнитьПоШаблону</name>
    <id>1</id>
    <use><common>true</common></use>
    <action xsi:type="form:FormCommandHandlerContainer">
      <handler><name>ЗаполнитьПоШаблонуОбработчик</name></handler>
    </action>
    <currentRowUse>DontUse</currentRowUse>
  </formCommands>
  <formCommands>
    <name>Дополненная</name>
    <action xsi:type="form:FormExtensionCommandHandlerContainer">
      <handlers><name>Расш_До</name><callType>Before</callType></handlers>
      <handlers><name>Расш_После</name><callType>After</callType></handlers>
    </action>
  </formCommands>
  <formCommands>
    <name>ПоказатьСводку</name>
    <id>2</id>
  </formCommands>
  <items xsi:type="form:Button">
    <name>КнопкаШаблон</name>
    <id>5</id>
    <commandName>Form.Command.ЗаполнитьПоШаблону</commandName>
  </items>
</form:Form>"#;
        let h = parse_mdo_form_handlers(form);
        let cmd = h
            .iter()
            .find(|x| x.kind == "command")
            .expect("команда формы должна разобраться");
        assert_eq!(
            cmd.event, "ЗаполнитьПоШаблону",
            "имя команды — как на кнопке"
        );
        assert_eq!(cmd.handler, "ЗаполнитьПоШаблонуОбработчик");
        assert_eq!(cmd.element, None);
        // Команду основы расширение дополняет вызовами до и после.
        let added: Vec<_> = h
            .iter()
            .filter(|x| x.event == "Дополненная")
            .map(|x| (x.handler.as_str(), x.kind))
            .collect();
        assert_eq!(added, [("Расш_До", "command"), ("Расш_После", "command")]);
        // Событие формы осталось событием и не потерялось.
        assert!(h
            .iter()
            .any(|x| x.kind == "event" && x.handler == "ПриСозданииНаСервере"));
        // Команда без обработчика привязки не даёт.
        assert!(!h.iter().any(|x| x.event == "ПоказатьСводку"));
        // Имя кнопки командой не становится.
        assert!(!h.iter().any(|x| x.event == "КнопкаШаблон"));
    }

    #[test]
    fn form_handlers_carry_owning_element() {
        let form = r#"<?xml version="1.0" encoding="UTF-8"?>
<form:Form xmlns:form="http://g5.1c.ru/v8/dt/form" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <items xsi:type="form:FormGroup">
    <name>ГруппаШапка</name>
    <items xsi:type="form:FormField">
      <name>Дата</name>
      <handlers><event>OnChange</event><name>ДатаПриИзменении</name></handlers>
      <extendedTooltip><name>ДатаПодсказка</name></extendedTooltip>
    </items>
  </items>
  <handlers><event>OnOpen</event><name>ПриОткрытии</name></handlers>
</form:Form>"#;
        let h = parse_mdo_form_handlers(form);
        assert_eq!(h.len(), 2);
        let on_change = h.iter().find(|x| x.handler == "ДатаПриИзменении").unwrap();
        // Владелец — ближайший элемент, а не группа и не имя подсказки.
        assert_eq!(on_change.element.as_deref(), Some("Дата"));
        let on_open = h.iter().find(|x| x.handler == "ПриОткрытии").unwrap();
        assert_eq!(on_open.element, None);
    }

    #[test]
    fn event_subscription_parsed() {
        let mdo = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:EventSubscription xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="x">
  <name>ПодписьПриПроведении</name>
  <synonym><key>ru</key><value>Подпись при проведении</value></synonym>
  <source><types>DocumentObject.АвансовыйОтчет</types></source>
  <event>Posting</event>
  <handler>CommonModule.УчетЗарплаты.ПриПроведении</handler>
</mdclass:EventSubscription>"#;
        let sub = parse_mdo_event_subscription(mdo).unwrap();
        assert_eq!(sub.name, "ПодписьПриПроведении");
        // Posting → русское событие (как у формата Конфигуратора).
        assert_eq!(sub.event, "ОбработкаПроведения");
        assert_eq!(sub.handler_module, "CommonModule.УчетЗарплаты");
        assert_eq!(sub.handler_proc, "ПриПроведении");
        assert_eq!(sub.sources, vec!["cfg:DocumentObject.АвансовыйОтчет"]);
        assert!(!sub.adopted);
    }

    /// Подписка, заимствованная расширением, в раскладке EDT: признак
    /// `objectBelonging` записан так же, как у заимствованных объектов EDT,
    /// события и обработчика нет — только источники, добавленные расширением.
    #[test]
    fn adopted_event_subscription_parsed() {
        let mdo = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:EventSubscription xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="x" extendedConfigurationObject="y">
  <name>ПриЗаписиДокумента</name>
  <objectBelonging>Adopted</objectBelonging>
  <source><types>DocumentObject.Расш1Документ</types></source>
</mdclass:EventSubscription>"#;
        let sub = parse_mdo_event_subscription(mdo).unwrap();
        assert!(sub.adopted);
        assert_eq!(sub.name, "ПриЗаписиДокумента");
        assert_eq!(sub.sources, vec!["cfg:DocumentObject.Расш1Документ"]);
        assert_eq!(sub.event, "");
        assert_eq!(sub.handler_proc, "");
        // Своя подписка без события и обработчика по-прежнему не берётся.
        assert!(parse_mdo_event_subscription(&mdo.replace("Adopted", "Native")).is_none());
    }
    #[test]
    fn config_refs_cover_four_kinds() {
        // Состав подсистемы: прямые теги <content> с полным именем объекта.
        let sub = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Subsystem xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="s">
  <name>Продажи</name>
  <content>Catalog.Контрагенты</content>
  <content>Document.ЗаказКлиента</content>
</mdclass:Subsystem>"#;
        assert_eq!(
            parse_mdo_config_refs("Subsystem", sub)
                .iter()
                .map(|r| (r.0, r.1.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("subsystem_content", "Catalog.Контрагенты".to_string()),
                ("subsystem_content", "Document.ЗаказКлиента".to_string()),
            ]
        );

        // Состав плана обмена: <content> — обёртка, имя лежит в <mdObject>.
        let ep = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:ExchangePlan xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="e">
  <name>Обмен</name>
  <content>
    <mdObject>Constant.ВестиУчет</mdObject>
    <autoRecord>Allow</autoRecord>
  </content>
</mdclass:ExchangePlan>"#;
        assert_eq!(
            parse_mdo_config_refs("ExchangePlan", ep)
                .iter()
                .map(|r| (r.0, r.1.clone()))
                .collect::<Vec<_>>(),
            vec![("exchange_plan_content", "Constant.ВестиУчет".to_string())]
        );

        // Цели определяемого типа: ссылочные становятся рёбрами, примитивы нет.
        let dt = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:DefinedType xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="d">
  <name>Партнер</name>
  <type>
    <types>CatalogRef.Контрагенты</types>
    <types>DocumentRef.ЗаказКлиента</types>
    <types>String</types>
  </type>
</mdclass:DefinedType>"#;
        let refs = parse_mdo_config_refs("DefinedType", dt);
        assert_eq!(
            refs.iter().map(|r| (r.0, r.1.clone())).collect::<Vec<_>>(),
            vec![
                ("defined_type_content", "Catalog.Контрагенты".to_string()),
                ("defined_type_content", "Document.ЗаказКлиента".to_string()),
            ],
            "строковый тип ребром не становится"
        );
        assert!(refs.iter().all(|r| r.3), "две цели — составной тип");

        // Функциональная опция: расположение (объект + сырое значение) и состав.
        let fo = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:FunctionalOption xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="f">
  <name>ВестиУчетПоСкладам</name>
  <location>InformationRegister.Настройки.Resource.Значение</location>
  <content>Document.ЗаказКлиента.Attribute.Склад</content>
</mdclass:FunctionalOption>"#;
        let refs = parse_mdo_config_refs("FunctionalOption", fo);
        assert_eq!(
            refs.iter()
                .map(|r| (r.0, r.1.clone(), r.2.clone()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "functional_option_location",
                    "InformationRegister.Настройки".to_string(),
                    "InformationRegister.Настройки.Resource.Значение".to_string()
                ),
                (
                    "functional_option_content",
                    "Document.ЗаказКлиента.Attribute.Склад".to_string(),
                    String::new()
                ),
            ]
        );

        // Вид без конфигурационных рёбер — пустой результат без разбора.
        assert!(parse_mdo_config_refs("Catalog", sub).is_empty());
    }

    /// Макеты объекта в EDT описаны элементами `<templates>` внутри `.mdo`
    /// владельца: имя, синоним (ru) и вид. Вид по умолчанию EDT не пишет —
    /// это табличный документ.
    #[test]
    fn templates_read_name_synonym_and_type() {
        let mdo = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Report xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="r">
  <name>АнализНачисленийИУдержаний</name>
  <synonym><key>ru</key><value>Анализ начислений и удержаний</value></synonym>
  <mainDataCompositionSchema>Report.АнализНачисленийИУдержаний.Template.ОсновнаяСхемаКомпоновкиДанных</mainDataCompositionSchema>
  <templates uuid="t1">
    <name>ОсновнаяСхемаКомпоновкиДанных</name>
    <synonym><key>ru</key><value>Основная схема компоновки данных</value></synonym>
    <templateType>DataCompositionSchema</templateType>
  </templates>
  <templates uuid="t2">
    <name>ПФ_MXL_РасчетныйЛисток</name>
    <synonym><key>ru</key><value>Расчетный листок</value></synonym>
  </templates>
  <templates uuid="t3">
    <name>БезСинонима</name>
  </templates>
</mdclass:Report>"#;
        let t = parse_mdo_templates(mdo);
        assert_eq!(t.len(), 3, "три макета: {t:?}");
        assert_eq!(t[0].name, "ОсновнаяСхемаКомпоновкиДанных");
        assert_eq!(t[0].template_type, "DataCompositionSchema");
        assert_eq!(
            t[0].synonym.as_deref(),
            Some("Основная схема компоновки данных")
        );
        // Вид по умолчанию в EDT не пишется → табличный документ.
        assert_eq!(t[1].name, "ПФ_MXL_РасчетныйЛисток");
        assert_eq!(t[1].template_type, "SpreadsheetDocument");
        assert_eq!(t[1].synonym.as_deref(), Some("Расчетный листок"));
        assert_eq!(t[2].template_type, "SpreadsheetDocument");
        assert_eq!(t[2].synonym, None);
        // Синоним САМОГО объекта макетом не считается.
        assert!(!t.iter().any(|x| x.name == "АнализНачисленийИУдержаний"));
    }

    #[test]
    fn templates_absent_gives_empty_vec() {
        let mdo = r#"<?xml version="1.0" encoding="UTF-8"?>
<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="c">
  <name>Товары</name>
  <synonym><key>ru</key><value>Товары</value></synonym>
</mdclass:Catalog>"#;
        assert!(parse_mdo_templates(mdo).is_empty());
    }

    // ── #122: тип значения характеристик ПВХ в графе ──────────────────────

    fn characteristic_types_mdo(root: &str, value_types: &[&str]) -> String {
        let types: String = value_types
            .iter()
            .map(|t| format!("    <types>{t}</types>\n"))
            .collect();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <mdclass:{root} xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\">\n\
             <name>ВидыСубконто</name>\n\
             <type>\n{types}</type>\n\
             <attributes><name>Владелец</name><type><types>CatalogRef.Склады</types></type></attributes>\n\
             <predefined><items id=\"a1\"><name>Прочий</name>\
             <type><types>CatalogRef.Номенклатура</types></type></items></predefined>\n\
             </mdclass:{root}>"
        )
    }

    #[test]
    fn characteristic_value_type_gives_value_type_edges_edt() {
        let mdo = characteristic_types_mdo(
            "ChartOfCharacteristicTypes",
            &[
                "CatalogRef.Склады",
                "DocumentRef.АвансовыйОтчет",
                "CatalogRef.Склады",
                "String",
            ],
        );
        let mut edges: Vec<(String, String, &str, bool)> = parse_mdo_datalinks_xml(&mdo)
            .unwrap()
            .into_iter()
            .map(|e| (e.from_path, e.to_object, e.link_kind, e.is_composite))
            .collect();
        edges.sort();
        let s = |v: &str| v.to_string();
        // Повтор схлопнут, скаляр отброшен, тип предопределённого элемента не
        // попадает, ребро реквизита с той же целью сохраняется.
        assert_eq!(
            edges,
            vec![
                (s("Type"), s("Catalog.Склады"), "value_type", true),
                (s("Type"), s("Document.АвансовыйОтчет"), "value_type", true),
                (s("Владелец"), s("Catalog.Склады"), "attr", false),
            ]
        );
        // Корневой тип константы в граф не идёт.
        let constant = characteristic_types_mdo("Constant", &["CatalogRef.Организации"]);
        assert!(parse_mdo_datalinks_xml(&constant)
            .unwrap()
            .iter()
            .all(|e| e.link_kind != "value_type"));
    }

    #[test]
    fn characteristic_value_type_keeps_composite_cap_edt() {
        let names: Vec<String> = (0..31).map(|i| format!("CatalogRef.Спр{i}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let value_type = |types: &[&str]| -> Vec<DataLinkEdge> {
            parse_mdo_datalinks_xml(&characteristic_types_mdo(
                "ChartOfCharacteristicTypes",
                types,
            ))
            .unwrap()
            .into_iter()
            .filter(|e| e.link_kind == "value_type")
            .collect()
        };
        assert_eq!(value_type(&refs[..30]).len(), 30);
        let over = value_type(&refs);
        assert_eq!(over.len(), 32, "пометка и все цели");
        assert_eq!(over[0].to_object, "*Multiple");
    }
}
