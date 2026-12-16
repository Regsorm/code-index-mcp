// Парсер `EventSubscriptions/<Name>.xml` — XML-описаний подписок на события 1С.
//
// Подписка связывает событие платформы (`ПриЗаписи` у документа) с
// процедурой общего модуля. Пример:
//
//   <MetaDataObject>
//     <EventSubscription>
//       <Properties>
//         <Name>ОбновлениеСрезаПриЗаписи</Name>
//         <Source>
//           <Type>
//             <v8:Type>cfg:DocumentRef.РеализацияТоваровУслуг</v8:Type>
//             <v8:Type>cfg:DocumentRef.ПоступлениеТоваровУслуг</v8:Type>
//           </Type>
//         </Source>
//         <Event>ПриЗаписи</Event>
//         <Handler>ОбновлениеСреза.ПриЗаписиДокумента</Handler>
//       </Properties>
//     </EventSubscription>
//   </MetaDataObject>
//
// Из этого мы извлекаем:
// - имя подписки (для UNIQUE-ключа в БД),
// - событие,
// - handler в формате `Module.Procedure` → разбиваем на module/proc,
// - список источников — типы, к которым привязана подписка.

use std::path::Path;

use anyhow::{Context, Result};
use quick_xml::events::Event;
use quick_xml::Reader;

use super::{general_ref_text, BytesTextExt};

/// Описание одной подписки на событие.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSubscription {
    /// Имя подписки (`Name` из XML).
    pub name: String,
    /// Событие платформы (`Event`): `ПриЗаписи`, `ПередЗаписью`, ...
    pub event: String,
    /// Имя общего модуля, в котором лежит обработчик.
    /// Извлекается из `Handler` = `Module.Procedure` — это всё до последней точки.
    pub handler_module: String,
    /// Имя процедуры — всё после последней точки.
    pub handler_proc: String,
    /// Источники: типы объектов, к которым привязана подписка.
    /// Полные строки как в XML (`cfg:DocumentRef.РеализацияТоваровУслуг`).
    pub sources: Vec<String>,
    /// Наборы типов, включая ссылки на определяемые типы.
    pub type_sets: Vec<String>,
    /// Неизвестные элементы описания источника: не скрывать неполноту.
    pub source_warnings: Vec<String>,
    /// Подписка основной конфигурации, заимствованная расширением
    /// (`<ObjectBelonging>Adopted</ObjectBelonging>`). Такая подписка в выгрузке
    /// расширения несёт только добавленные расширением источники: событие и
    /// обработчик задаёт основная конфигурация, и `event`/`handler_*` пусты.
    pub adopted: bool,
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct SourceTypes {
    pub sources: Vec<String>,
    pub type_sets: Vec<String>,
    pub warnings: Vec<String>,
}

/// Сохраняет исходные типы без потери Object/Manager/RecordSet и TypeSet.
/// Подходит и для Source подписки, и для корневого Type определяемого типа.
pub fn parse_source_types(content: &str, container: &str) -> Result<SourceTypes> {
    let mut reader = Reader::from_str(content);
    let mut stack: Vec<String> = Vec::new();
    let mut active = None;
    let mut out = SourceTypes::default();
    let mut acc = String::new();
    loop {
        match reader.read_event()? {
            Event::Start(e) => {
                let raw = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                let local = local_name(raw.as_bytes());
                if local == container && stack.last().is_some_and(|s| s == "Properties") {
                    active = Some(stack.len());
                } else if active.is_some() && !matches!(local.as_str(), "Type" | "TypeSet") {
                    // Qualifiers describe primitive values; they are not source types.
                    if !matches!(
                        local.as_str(),
                        "StringQualifiers"
                            | "NumberQualifiers"
                            | "DateQualifiers"
                            | "BinaryDataQualifiers"
                            | "Length"
                            | "AllowedLength"
                            | "Digits"
                            | "FractionDigits"
                            | "AllowedSign"
                            | "DateFractions"
                    ) {
                        out.warnings.push(format!("unknown source element: {raw}"));
                    }
                }
                stack.push(local);
                acc.clear();
            }
            Event::Empty(e) if active.is_some() => {
                let raw = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                out.warnings.push(format!("empty source element: {raw}"));
            }
            Event::Text(t) if active.is_some() => acc.push_str(
                &t.unescape()
                    .map_err(|()| anyhow::anyhow!("invalid source text"))?,
            ),
            Event::GeneralRef(r) if active.is_some() => acc.push_str(&general_ref_text(&r)),
            Event::CData(t) if active.is_some() => acc.push_str(&String::from_utf8_lossy(&t)),
            Event::End(_) => {
                if active.is_some() {
                    let value = std::mem::take(&mut acc).trim().to_string();
                    if !value.is_empty() {
                        match stack.last().map(String::as_str) {
                            Some("Type") => out.sources.push(value),
                            Some("TypeSet") => out.type_sets.push(value),
                            _ => {}
                        }
                    }
                    if active == Some(stack.len() - 1) {
                        active = None;
                    }
                }
                stack.pop();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    out.sources.sort();
    out.sources.dedup();
    out.type_sets.sort();
    out.type_sets.dedup();
    out.warnings.sort();
    out.warnings.dedup();
    Ok(out)
}

/// Английские идентификаторы событий подписок и их русские имена.
const EVENT_NAMES: &[(&str, &str)] = &[
    ("BeforeWrite", "ПередЗаписью"),
    ("OnWrite", "ПриЗаписи"),
    ("AfterWrite", "ПослеЗаписи"),
    ("BeforeDelete", "ПередУдалением"),
    ("OnCopy", "ПриКопировании"),
    ("Filling", "ОбработкаЗаполнения"),
    ("FillCheckProcessing", "ОбработкаПроверкиЗаполнения"),
    ("Posting", "ОбработкаПроведения"),
    ("UndoPosting", "ОбработкаУдаленияПроведения"),
    ("OnSetNewNumber", "ПриУстановкеНовогоНомера"),
    ("OnSetNewCode", "ПриУстановкеНовогоКода"),
    // Получение формы и представлений — встречаются в типовых конфигурациях
    // (в УТ это самая частая англоязычная подписка).
    ("FormGetProcessing", "ОбработкаПолученияФормы"),
    (
        "PresentationGetProcessing",
        "ОбработкаПолученияПредставления",
    ),
    (
        "PresentationFieldsGetProcessing",
        "ОбработкаПолученияПолейПредставления",
    ),
    // Обмен данными между узлами планов обмена.
    ("OnSendDataToMaster", "ПриОтправкеДанныхГлавному"),
    ("OnSendDataToSlave", "ПриОтправкеДанныхПодчиненному"),
    ("OnSendNodeDataToSlave", "ПриОтправкеДанныхУзлаПодчиненному"),
    ("OnReceiveDataFromMaster", "ПриПолученииДанныхОтГлавного"),
    ("OnReceiveDataFromSlave", "ПриПолученииДанныхОтПодчиненного"),
    // Прочие события объектов, встречающиеся в подписках.
    ("BeforeDeleteAtServer", "ПередУдалениемНаСервере"),
    ("ChoiceDataGetProcessing", "ОбработкаПолученияДанныхВыбора"),
    ("OnCopyAtServer", "ПриКопированииНаСервере"),
];

/// Нормализует имя события подписки к русскому виду (как в конфигураторе 1С).
///
/// В XML-выгрузке `<Event>` может хранить английский идентификатор платформы
/// (`OnWrite`, `Posting`) — так выгружают многие конфигурации (УТ, КА). Другие
/// пишут уже русское имя (`ПриЗаписи`). Чтобы тул всегда отдавал единообразные
/// русские названия, известные английские значения переводим, а неизвестные
/// или уже-русские — возвращаем без изменений (ничего не теряем).
pub fn event_to_russian(event: &str) -> &str {
    EVENT_NAMES
        .iter()
        .find(|(english, _)| *english == event)
        .map_or(event, |&(_, russian)| russian)
}

/// То же соответствие для фильтра инструмента: английское имя события
/// опознаётся в любом регистре (`onwrite` → `ПриЗаписи`). Разбор выгрузки
/// идёт через [`event_to_russian`] и от регистра по-прежнему зависит.
pub fn event_filter_to_russian(event: &str) -> &str {
    EVENT_NAMES
        .iter()
        .find(|(english, _)| english.eq_ignore_ascii_case(event))
        .map_or(event, |&(_, russian)| russian)
}

/// Распарсить XML-описание подписки.
pub fn parse_event_subscription_xml(content: &str) -> Result<Option<EventSubscription>> {
    let mut subscription = parse_raw_event_subscription_xml(content)?;
    if let Some(sub) = &mut subscription {
        sub.event = event_to_russian(&sub.event).to_string();
    }
    Ok(subscription)
}

pub(crate) fn parse_raw_event_subscription_xml(content: &str) -> Result<Option<EventSubscription>> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);

    let mut buf = Vec::new();
    let mut tag_stack: Vec<String> = Vec::new();
    let mut name: Option<String> = None;
    let mut event_value: Option<String> = None;
    let mut handler_value: Option<String> = None;
    let mut in_subscription = false;
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = local_name(e.name().as_ref());
                if local == "EventSubscription" {
                    in_subscription = true;
                }
                tag_stack.push(local);
            }
            Ok(Event::End(e)) => {
                if in_subscription {
                    let parent = tag_stack.last().map(|s| s.as_str()).unwrap_or("");
                    let value = std::mem::take(&mut acc).trim().to_string();
                    if !value.is_empty() {
                        match parent {
                            "Name" => {
                                if tag_stack.iter().any(|t| t == "Properties") && name.is_none() {
                                    name = Some(value);
                                }
                            }
                            "Event" => {
                                if tag_stack.iter().any(|t| t == "Properties") {
                                    event_value = Some(value);
                                }
                            }
                            "Handler" => handler_value = Some(value),
                            _ => {}
                        }
                    }
                } else {
                    acc.clear();
                }
                let local = local_name(e.name().as_ref());
                if local == "EventSubscription" {
                    in_subscription = false;
                }
                tag_stack.pop();
            }
            Ok(Event::Text(text)) => {
                if !in_subscription {
                    continue;
                }
                let parent = tag_stack.last().map(|s| s.as_str()).unwrap_or("");
                if matches!(parent, "Name" | "Event" | "Handler") {
                    let txt = text.unescape().map(|s| s.into_owned()).unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if in_subscription {
                    let parent = tag_stack.last().map(|s| s.as_str()).unwrap_or("");
                    if matches!(parent, "Name" | "Event" | "Handler") {
                        acc.push_str(&general_ref_text(&r));
                    }
                }
            }
            Ok(Event::Empty(_)) => acc.clear(),
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "EventSubscription XML: ошибка парсинга на позиции {}: {}",
                    reader.buffer_position(),
                    e
                ));
            }
            _ => {}
        }
        buf.clear();
    }

    let Some(name) = name else {
        return Ok(None);
    };
    let adopted =
        super::object_attributes::parse_object_belonging(content).as_deref() == Some("Adopted");
    // У заимствованной подписки события и обработчика в выгрузке расширения нет:
    // их задаёт основная конфигурация. Своя подписка без них некорректна.
    let (event, handler) = match (event_value, handler_value) {
        (Some(event), Some(handler)) => (event, handler),
        (event, handler) if adopted => (event.unwrap_or_default(), handler.unwrap_or_default()),
        _ => return Ok(None),
    };

    // Handler разбиваем по последней точке. Если точки нет — handler_module
    // пустой; такая подписка некорректна, но мы её не валим — caller увидит
    // пустой module и решит сам, как реагировать (как правило, warn).
    let (module, proc_) = match handler.rfind('.') {
        Some(idx) => (handler[..idx].to_string(), handler[idx + 1..].to_string()),
        None => (String::new(), handler),
    };

    let source_types = parse_source_types(content, "Source")?;
    Ok(Some(EventSubscription {
        name,
        event,
        handler_module: module,
        handler_proc: proc_,
        sources: source_types.sources,
        type_sets: source_types.type_sets,
        source_warnings: source_types.warnings,
        adopted,
    }))
}

/// Прочитать XML подписки по пути.
pub fn parse_event_subscription_file(path: &Path) -> Result<Option<EventSubscription>> {
    if !path.is_file() {
        return Ok(None);
    }
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Не удалось прочитать {}", path.display()))?;
    parse_event_subscription_xml(&content)
}

fn local_name(name: &[u8]) -> String {
    let s = String::from_utf8_lossy(name).into_owned();
    match s.find(':') {
        Some(idx) => s[idx + 1..].to_string(),
        None => s,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sources_preserve_sets_defined_types_and_unknown_elements() {
        let xml = r#"<MetaDataObject xmlns:v8="urn:v8"><EventSubscription><Properties>
          <Name>Подписка</Name><Source>
            <v8:Type>cfg:DocumentManager.Заказ</v8:Type>
            <v8:TypeSet>cfg:DocumentObject</v8:TypeSet>
            <v8:TypeSet>cfg:DefinedType.Набор</v8:TypeSet>
            <v8:FutureSource>cfg:DocumentObject.Заказ</v8:FutureSource>
          </Source><Event>BeforeWrite</Event><Handler>Модуль.Обработчик</Handler>
        </Properties></EventSubscription></MetaDataObject>"#;
        let sub = super::parse_event_subscription_xml(xml).unwrap().unwrap();
        assert_eq!(sub.sources, ["cfg:DocumentManager.Заказ"]);
        assert_eq!(
            sub.type_sets,
            ["cfg:DefinedType.Набор", "cfg:DocumentObject"]
        );
        assert_eq!(sub.source_warnings.len(), 1);
        assert!(sub.source_warnings[0].contains("FutureSource"));
    }

    #[test]
    fn defined_type_parser_preserves_roles_entities_and_sets() {
        let xml = r#"<MetaDataObject xmlns:v8="urn:v8"><DefinedType><Properties>
          <Type><v8:Type>cfg:DocumentObject.А&amp;Б</v8:Type>
          <v8:TypeSet><![CDATA[cfg:CatalogObject]]></v8:TypeSet></Type>
        </Properties></DefinedType></MetaDataObject>"#;
        let types = super::parse_source_types(xml, "Type").unwrap();
        assert_eq!(types.sources, ["cfg:DocumentObject.А&Б"]);
        assert_eq!(types.type_sets, ["cfg:CatalogObject"]);
        assert!(types.warnings.is_empty());
    }
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns:v8="http://v8.1c.ru/8.3/data/core">
  <EventSubscription uuid="abc">
    <Properties>
      <Name>ОбновлениеСрезаПриЗаписи</Name>
      <Source>
        <Type>
          <v8:Type>cfg:DocumentRef.РеализацияТоваровУслуг</v8:Type>
          <v8:Type>cfg:DocumentRef.ПоступлениеТоваровУслуг</v8:Type>
        </Type>
      </Source>
      <Event>ПриЗаписи</Event>
      <Handler>ОбновлениеСреза.ПриЗаписиДокумента</Handler>
    </Properties>
  </EventSubscription>
</MetaDataObject>
"#;

    #[test]
    fn parses_full_subscription() {
        let sub = parse_event_subscription_xml(SAMPLE).unwrap().unwrap();
        assert_eq!(sub.name, "ОбновлениеСрезаПриЗаписи");
        assert_eq!(sub.event, "ПриЗаписи");
        assert_eq!(sub.handler_module, "ОбновлениеСреза");
        assert_eq!(sub.handler_proc, "ПриЗаписиДокумента");
        assert_eq!(sub.sources.len(), 2);
        assert!(sub
            .sources
            .iter()
            .any(|s| s.contains("РеализацияТоваровУслуг")));
    }

    /// Разделённое сущностью имя подписки должно собираться целиком, включая
    /// пробелы по обе стороны раскрытого амперсанда.
    #[test]
    fn сущность_в_имени_подписки_сохраняется() {
        let xml = r#"<MetaDataObject><EventSubscription><Properties>
          <Name>Обновление &amp; Среза</Name><Event>OnWrite</Event>
          <Handler>Модуль.Обработчик</Handler>
        </Properties></EventSubscription></MetaDataObject>"#;
        let sub = parse_event_subscription_xml(xml).unwrap().unwrap();
        assert_eq!(sub.name, "Обновление & Среза");
    }

    /// Подписка, заимствованная расширением: в выгрузке расширения у неё нет
    /// события и обработчика, только добавленные источники. Раньше такая
    /// подписка отбрасывалась целиком вместе с этими источниками.
    #[test]
    fn adopted_subscription_without_event_and_handler_is_kept() {
        let xml = r#"<MetaDataObject xmlns:v8="urn:v8"><EventSubscription uuid="1"><InternalInfo/><Properties>
          <ObjectBelonging>Adopted</ObjectBelonging>
          <Name>ПриЗаписиДокумента</Name><Comment/>
          <ExtendedConfigurationObject>2</ExtendedConfigurationObject>
          <Source><v8:Type>cfg:DocumentObject.Расш1Документ</v8:Type></Source>
        </Properties></EventSubscription></MetaDataObject>"#;
        let sub = parse_event_subscription_xml(xml).unwrap().unwrap();
        assert!(sub.adopted);
        assert_eq!(sub.name, "ПриЗаписиДокумента");
        assert_eq!(sub.sources, ["cfg:DocumentObject.Расш1Документ"]);
        assert_eq!((sub.event.as_str(), sub.handler_module.as_str()), ("", ""));
        assert_eq!(sub.handler_proc, "");
        // Своя подписка без события и обработчика по-прежнему не берётся.
        let own = xml.replace("Adopted", "Native");
        assert!(parse_event_subscription_xml(&own).unwrap().is_none());
        // Обычная подписка заимствованной не считается.
        assert!(
            !parse_event_subscription_xml(SAMPLE)
                .unwrap()
                .unwrap()
                .adopted
        );
    }

    #[test]
    fn returns_none_for_xml_without_subscription_block() {
        let xml = r#"<?xml version="1.0"?><MetaDataObject></MetaDataObject>"#;
        assert!(parse_event_subscription_xml(xml).unwrap().is_none());
    }

    #[test]
    fn handler_without_dot_yields_empty_module() {
        let xml = r#"<?xml version="1.0"?>
<MetaDataObject>
  <EventSubscription>
    <Properties>
      <Name>X</Name>
      <Event>E</Event>
      <Handler>BareName</Handler>
    </Properties>
  </EventSubscription>
</MetaDataObject>
"#;
        let sub = parse_event_subscription_xml(xml).unwrap().unwrap();
        assert_eq!(sub.handler_module, "");
        assert_eq!(sub.handler_proc, "BareName");
    }

    #[test]
    fn normalizes_english_event_to_russian() {
        let xml = r#"<?xml version="1.0"?>
<MetaDataObject>
  <EventSubscription>
    <Properties>
      <Name>Sub</Name>
      <Event>OnWrite</Event>
      <Handler>Mod.Proc</Handler>
    </Properties>
  </EventSubscription>
</MetaDataObject>
"#;
        let sub = parse_event_subscription_xml(xml).unwrap().unwrap();
        assert_eq!(sub.event, "ПриЗаписи");
        let raw = parse_raw_event_subscription_xml(xml).unwrap().unwrap();
        assert_eq!(raw.event, "OnWrite");
    }

    #[test]
    fn event_to_russian_maps_known_and_keeps_unknown() {
        assert_eq!(event_to_russian("BeforeWrite"), "ПередЗаписью");
        assert_eq!(event_to_russian("Posting"), "ОбработкаПроведения");
        assert_eq!(
            event_to_russian("UndoPosting"),
            "ОбработкаУдаленияПроведения"
        );
        assert_eq!(event_to_russian("OnSetNewCode"), "ПриУстановкеНовогоКода");
        // уже-русское — без изменений
        assert_eq!(event_to_russian("ПриЗаписи"), "ПриЗаписи");
        // неизвестное — без изменений
        assert_eq!(
            event_to_russian("СовсемДругоеСобытие"),
            "СовсемДругоеСобытие"
        );
    }

    #[test]
    fn event_filter_ignores_case_and_parsing_does_not() {
        assert_eq!(event_filter_to_russian("onwrite"), "ПриЗаписи");
        assert_eq!(event_filter_to_russian("POSTING"), "ОбработкаПроведения");
        assert_eq!(event_filter_to_russian("ПриЗаписи"), "ПриЗаписи");
        // Разбор выгрузки прежний: значение в ином регистре не переводится.
        assert_eq!(event_to_russian("onwrite"), "onwrite");
    }

    /// События, которые раньше оставались английскими на живых конфигурациях:
    /// в УТ это 22 подписки из 345, и поиск по русскому имени их не находил.
    #[test]
    fn event_to_russian_covers_form_and_exchange_events() {
        assert_eq!(
            event_to_russian("FormGetProcessing"),
            "ОбработкаПолученияФормы"
        );
        assert_eq!(
            event_to_russian("PresentationGetProcessing"),
            "ОбработкаПолученияПредставления"
        );
        assert_eq!(
            event_to_russian("PresentationFieldsGetProcessing"),
            "ОбработкаПолученияПолейПредставления"
        );
        assert_eq!(
            event_to_russian("OnSendDataToMaster"),
            "ПриОтправкеДанныхГлавному"
        );
        assert_eq!(
            event_to_russian("OnSendNodeDataToSlave"),
            "ПриОтправкеДанныхУзлаПодчиненному"
        );
        assert_eq!(
            event_to_russian("OnReceiveDataFromSlave"),
            "ПриПолученииДанныхОтПодчиненного"
        );
    }
}
