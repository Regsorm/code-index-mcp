// Парсинг `ConfigDumpInfo.xml` — служебного файла рядом с
// `Configuration.xml`, который содержит хеши версий каждого
// объекта/формы/модуля конфигурации.
//
// Файл создаётся платформой 1С при `DumpConfigToFiles`, лежит в том же
// каталоге что и `Configuration.xml`. Структура (упрощённо):
//
// ```xml
// <ConfigDumpInfo configVersion="...">
//   <Metadata name="Catalog.Контрагенты" id="aaaaaaaa-..." configVersion="42a1b2..."/>
//   <Metadata name="Catalog.Контрагенты.Form.ФормаЭлемента" id="bbbbbbbb-..." configVersion="ce93..."/>
//   <Metadata name="Catalog.Контрагенты.Form.ФормаЭлемента.Module"
//             id="bbbbbbbb-...Module" configVersion="..."/>
//   ...
// </ConfigDumpInfo>
// ```
//
// Что нам интересует:
// * `id` без точки — это «чистый» UUID объекта или формы.
//   Берём в map (uuid → configVersion).
// * `id` с точкой — это suffix к UUID «.Module» / «.ManagerModule» / ...,
//   таких записей миллионы для большой конфигурации, и configVersion
//   модуля совпадает с configVersion владельца. Не храним отдельно.
//
// Файл может быть тяжёлым (десятки МБ). Используем `quick_xml` event-стрим
// без построения DOM.

use anyhow::Result;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::HashMap;
use std::path::Path;

/// Счёт открытых тегов. Обрыв между тегами `quick_xml` ошибкой не считает:
/// файл просто кончается раньше закрывающих.
fn track_open_tags(event: &quick_xml::Result<Event>, open_tags: &mut usize) {
    match event {
        Ok(Event::Start(_)) => *open_tags += 1,
        Ok(Event::End(_)) => *open_tags = open_tags.saturating_sub(1),
        _ => {}
    }
}

fn truncated(open_tags: usize) -> anyhow::Error {
    anyhow::anyhow!("ConfigDumpInfo.xml: файл оборван, не закрыто тегов: {open_tags}")
}

/// Прочитать `ConfigDumpInfo.xml` и вернуть карту UUID → configVersion
/// для всех объектов и форм. Записи с suffix-id (`uuid.Module`) пропускаются.
///
/// Возвращает пустой map если файл отсутствует или нечитаемый — ошибки
/// не бросаются, потому что `ConfigDumpInfo.xml` опционален: для свежей
/// выгрузки он есть, для архивных — может быть удалён.
pub fn parse_config_dump_info(cfg_root: &Path) -> Result<HashMap<String, String>> {
    let path = cfg_root.join("ConfigDumpInfo.xml");
    if !path.is_file() {
        return Ok(HashMap::new());
    }
    let content = crate::xml::read_text(&path)?;
    parse_config_dump_info_str(&content)
}

/// Тот же парсинг, но из строки (для тестов и mock-сценариев).
///
/// Ошибка разбора — именно ошибка, а не «пустая опись»: наполовину прочитанный
/// файл (платформа ещё дописывает выгрузку) неотличим от честного списка, а
/// потребитель по такому списку удаляет из индекса всё, чего в нём нет.
pub fn parse_config_dump_info_str(xml: &str) -> Result<HashMap<String, String>> {
    let mut result: HashMap<String, String> = HashMap::new();
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut buf = Vec::new();
    let mut open_tags = 0usize;
    loop {
        let event = reader.read_event_into(&mut buf);
        track_open_tags(&event, &mut open_tags);
        match event {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                // Тег может быть с namespace — ловим по local-name.
                let name = e.name();
                let raw = name.as_ref();
                let tag = std::str::from_utf8(raw).unwrap_or("");
                let local = tag.split(':').next_back().unwrap_or(tag);
                if local != "Metadata" {
                    continue;
                }
                let mut id: Option<String> = None;
                let mut config_version: Option<String> = None;
                for attr in e.attributes().flatten() {
                    match attr.key.as_ref() {
                        b"id" => {
                            id = attr
                                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .ok()
                                .map(|cow| cow.to_string());
                        }
                        b"configVersion" => {
                            config_version = attr
                                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .ok()
                                .map(|cow| cow.to_string());
                        }
                        _ => {}
                    }
                }
                if let (Some(id), Some(cv)) = (id, config_version) {
                    // Пропускаем suffix-id (`uuid.Module` / `uuid.FormModule` / ...) —
                    // configVersion модуля = configVersion владельца, дубликат
                    // не нужен.
                    if !id.contains('.') {
                        result.insert(id, cv);
                    }
                }
            }
            Ok(Event::Eof) if open_tags > 0 => return Err(truncated(open_tags)),
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "ConfigDumpInfo.xml: ошибка разбора на позиции {}: {}",
                    reader.buffer_position(),
                    e
                ))
            }
            _ => {}
        }
        buf.clear();
    }
    Ok(result)
}

/// Прочитать `ConfigDumpInfo.xml` и вернуть ВСЕ строки описи как пары
/// `(full_name, configVersion)`. В отличие от [`parse_config_dump_info`]
/// (карта uuid→cv только по объектам верхнего уровня) сохраняет КАЖДЫЙ
/// элемент `<Metadata>`, включая вложенные под-элементы (реквизиты, ТЧ,
/// значения перечислений) и модули (`<name>.Module`).
///
/// `full_name` — атрибут `name` (`Catalog.Контрагенты`,
/// `Catalog.Контрагенты.Attribute.ИНН`, `CommonModule.X.Module`).
/// `configVersion` есть у объектов и модулей; у структурных под-элементов
/// его в описи нет → пустая строка. Ключ строки — имя, `id` не нужен.
///
/// Пустой вектор если файл отсутствует/нечитаем (опись опциональна).
pub fn parse_config_dump_info_rows(cfg_root: &Path) -> Result<Vec<(String, String)>> {
    let path = cfg_root.join("ConfigDumpInfo.xml");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let content = crate::xml::read_text(&path)?;
    parse_config_dump_info_rows_str(&content)
}

/// Тот же разбор, но из строки (для тестов и mock-сценариев).
///
/// Как и у карты выше: оборванный файл — ошибка, а не короткий список. По
/// этому списку `reconcile_area` решает, какие объекты пропали из конфигурации,
/// и удаляет их из индекса каскадом; частичная опись означала бы тихую чистку
/// половины конфигурации.
pub fn parse_config_dump_info_rows_str(xml: &str) -> Result<Vec<(String, String)>> {
    let mut result: Vec<(String, String)> = Vec::new();
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut buf = Vec::new();
    let mut open_tags = 0usize;
    loop {
        let event = reader.read_event_into(&mut buf);
        track_open_tags(&event, &mut open_tags);
        match event {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.name();
                let raw = name.as_ref();
                let tag = std::str::from_utf8(raw).unwrap_or("");
                let local = tag.split(':').next_back().unwrap_or(tag);
                if local != "Metadata" {
                    continue;
                }
                let mut full_name: Option<String> = None;
                let mut config_version: Option<String> = None;
                for attr in e.attributes().flatten() {
                    match attr.key.as_ref() {
                        b"name" => {
                            full_name = attr
                                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .ok()
                                .map(|cow| cow.to_string());
                        }
                        b"configVersion" => {
                            config_version = attr
                                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .ok()
                                .map(|cow| cow.to_string());
                        }
                        _ => {}
                    }
                }
                // `name` обязателен (ключ строки); `configVersion` опционален —
                // у структурных под-элементов его нет, пишем пустую строку.
                if let Some(full_name) = full_name {
                    result.push((full_name, config_version.unwrap_or_default()));
                }
            }
            Ok(Event::Eof) if open_tags > 0 => return Err(truncated(open_tags)),
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "ConfigDumpInfo.xml: ошибка разбора на позиции {}: {}",
                    reader.buffer_position(),
                    e
                ))
            }
            _ => {}
        }
        buf.clear();
    }
    Ok(result)
}

/// Карта «идентификатор объекта → полное имя» из описи выгрузки.
/// Нужна там, где во внешних файлах объект указан идентификатором, а не
/// именем (состав подсистемы в выгрузке расширения). Берутся только чистые
/// идентификаторы — записи модулей (`uuid.Module`) пропускаются.
pub fn parse_config_dump_info_id_map(cfg_root: &Path) -> Result<HashMap<String, String>> {
    let path = cfg_root.join("ConfigDumpInfo.xml");
    if !path.is_file() {
        return Ok(HashMap::new());
    }
    let content = crate::xml::read_text(&path)?;
    parse_config_dump_info_id_map_str(&content)
}

/// Тот же разбор, но из строки (для тестов и mock-сценариев).
pub fn parse_config_dump_info_id_map_str(xml: &str) -> Result<HashMap<String, String>> {
    let mut result: HashMap<String, String> = HashMap::new();
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut buf = Vec::new();
    let mut open_tags = 0usize;
    loop {
        let event = reader.read_event_into(&mut buf);
        track_open_tags(&event, &mut open_tags);
        match event {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.name();
                let raw = name.as_ref();
                let tag = std::str::from_utf8(raw).unwrap_or("");
                let local = tag.split(':').next_back().unwrap_or(tag);
                if local != "Metadata" {
                    buf.clear();
                    continue;
                }
                let mut id: Option<String> = None;
                let mut full_name: Option<String> = None;
                for attr in e.attributes().flatten() {
                    match attr.key.as_ref() {
                        b"id" => {
                            id = attr
                                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .ok()
                                .map(|c| c.to_string())
                        }
                        b"name" => {
                            full_name = attr
                                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .ok()
                                .map(|c| c.to_string())
                        }
                        _ => {}
                    }
                }
                if let (Some(id), Some(full_name)) = (id, full_name) {
                    // `uuid.Module` и прочие суффиксные записи — не объекты.
                    if !id.contains('.') {
                        result.insert(id, full_name);
                    }
                }
            }
            Ok(Event::Eof) if open_tags > 0 => return Err(truncated(open_tags)),
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "ConfigDumpInfo.xml: ошибка разбора на позиции {}: {}",
                    reader.buffer_position(),
                    e
                ))
            }
            _ => {}
        }
        buf.clear();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_clean_uuids_only() {
        let xml = r#"<?xml version="1.0"?>
<ConfigDumpInfo configVersion="rootver">
  <Metadata name="Catalog.X" id="aaaaaaaa-1111-2222-3333-444444444444" configVersion="catver"/>
  <Metadata name="Catalog.X.Form.F" id="bbbbbbbb-5555-6666-7777-888888888888" configVersion="formver"/>
  <Metadata name="Catalog.X.Form.F.Module" id="bbbbbbbb-5555-6666-7777-888888888888.Module" configVersion="formver"/>
  <Metadata name="Catalog.X.ObjectModule" id="aaaaaaaa-1111-2222-3333-444444444444.ObjectModule" configVersion="catver"/>
</ConfigDumpInfo>"#;
        let map = parse_config_dump_info_str(xml).unwrap();
        // Только два чистых UUID — у каталога и у формы.
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get("aaaaaaaa-1111-2222-3333-444444444444")
                .map(String::as_str),
            Some("catver")
        );
        assert_eq!(
            map.get("bbbbbbbb-5555-6666-7777-888888888888")
                .map(String::as_str),
            Some("formver")
        );
    }

    #[test]
    fn empty_xml_returns_empty_map() {
        assert!(parse_config_dump_info_str("").unwrap().is_empty());
    }

    #[test]
    fn no_metadata_elements_returns_empty() {
        let xml = "<ConfigDumpInfo><Other/></ConfigDumpInfo>";
        assert!(parse_config_dump_info_str(xml).unwrap().is_empty());
    }

    #[test]
    fn missing_attributes_skipped() {
        let xml = r#"<ConfigDumpInfo>
            <Metadata name="X"/>
            <Metadata name="Y" id="some-id-without-cv"/>
            <Metadata name="Z" configVersion="cv-without-id"/>
            <Metadata name="OK" id="cccccccc-1234-5678-90ab-cdef00112233" configVersion="okver"/>
        </ConfigDumpInfo>"#;
        let map = parse_config_dump_info_str(xml).unwrap();
        assert_eq!(map.len(), 1);
        assert_eq!(
            map.get("cccccccc-1234-5678-90ab-cdef00112233")
                .map(String::as_str),
            Some("okver")
        );
    }

    #[test]
    fn does_not_panic_on_malformed_xml() {
        let _ = parse_config_dump_info_str("<<<not really xml>");
        let _ = parse_config_dump_info_str("</wrong>");
        let _ = parse_config_dump_info_rows_str("</wrong>");
    }

    /// Оборванная посередине опись (платформа ещё дописывает файл) — это
    /// ошибка, а НЕ короткий список: по короткому списку потребитель удалил бы
    /// из индекса всё, что не успело прочитаться.
    #[test]
    fn truncated_dump_info_is_error_not_short_list() {
        let full = r#"<?xml version="1.0"?>
<ConfigDumpInfo configVersion="rootver">
  <Metadata name="Catalog.X" id="aaaaaaaa-1111-2222-3333-444444444444" configVersion="v1"/>
  <Metadata name="Catalog.Y" id="bbbbbbbb-1111-2222-3333-444444444444" configVersion="v1"/>
  <Metadata name="Document.Z" id="cccccccc-1111-2222-3333-444444444444" configVersion="v1"/>
</ConfigDumpInfo>"#;
        // Целый файл читается полностью.
        assert_eq!(parse_config_dump_info_rows_str(full).unwrap().len(), 3);
        assert_eq!(parse_config_dump_info_str(full).unwrap().len(), 3);

        // Обрыв на середине: незакрытый корневой тег.
        let cut = &full[..full.len() / 2];
        assert!(
            parse_config_dump_info_rows_str(cut).is_err(),
            "оборванная опись обязана быть ошибкой, а не частичным списком"
        );
        assert!(parse_config_dump_info_str(cut).is_err());
        assert!(parse_config_dump_info_id_map_str(cut).is_err());
    }

    /// Обрыв на любой границе строки: теги целы, но файл не дописан.
    #[test]
    fn dump_info_cut_between_tags_is_error() {
        let full = r#"<?xml version="1.0"?>
<ConfigDumpInfo>
<ConfigVersions>
<Metadata name="Catalog.X" id="aaaaaaaa-1111-2222-3333-444444444444" configVersion="v1">
<Metadata name="Catalog.X.Attribute.Y" id="a1"/>
</Metadata>
<Metadata name="Catalog.Z" id="bbbbbbbb-1111-2222-3333-444444444444" configVersion="v1"/>
</ConfigVersions>
</ConfigDumpInfo>"#;
        let lines: Vec<&str> = full.lines().collect();
        for kept in 2..=lines.len() {
            let xml = lines[..kept].join("\n");
            let whole = kept == lines.len();
            assert_eq!(
                parse_config_dump_info_str(&xml).is_ok(),
                whole,
                "строк {kept}"
            );
            assert_eq!(
                parse_config_dump_info_rows_str(&xml).is_ok(),
                whole,
                "строк {kept}"
            );
            assert_eq!(
                parse_config_dump_info_id_map_str(&xml).is_ok(),
                whole,
                "строк {kept}"
            );
        }
        assert_eq!(parse_config_dump_info_rows_str(full).unwrap().len(), 3);
        // Перевод строки в конце файла обрывом не считается.
        assert!(parse_config_dump_info_rows_str(&format!("{full}\n")).is_ok());
    }

    #[test]
    fn id_map_binds_identifier_to_full_name() {
        let xml = r#"<ConfigDumpInfo>
            <Metadata name="Catalog.Контрагенты" id="aaaaaaaa-1111-2222-3333-444444444444" configVersion="v1"/>
            <Metadata name="Catalog.Контрагенты.Form.ФормаЭлемента" id="bbbbbbbb-1111-2222-3333-444444444444" configVersion="v1"/>
            <Metadata name="Catalog.Контрагенты.ObjectModule" id="aaaaaaaa-1111-2222-3333-444444444444.ObjectModule" configVersion="v1"/>
        </ConfigDumpInfo>"#;
        let map = parse_config_dump_info_id_map_str(xml).unwrap();
        // Суффиксные записи модулей не в счёт.
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get("aaaaaaaa-1111-2222-3333-444444444444")
                .map(String::as_str),
            Some("Catalog.Контрагенты")
        );
    }

    #[test]
    fn rows_keep_subelements_and_modules() {
        let xml = r#"<ConfigDumpInfo>
  <ConfigVersions>
    <Metadata name="Catalog.X" id="a" configVersion="catver">
      <Metadata name="Catalog.X.Attribute.Y" id="a1"/>
    </Metadata>
    <Metadata name="CommonModule.M" id="b" configVersion="modobj"/>
    <Metadata name="CommonModule.M.Module" id="b.0" configVersion="modver"/>
  </ConfigVersions>
</ConfigDumpInfo>"#;
        let rows = parse_config_dump_info_rows_str(xml).unwrap();
        // Объект + под-элемент (без cv) + объект-модуль + строка модуля = 4.
        assert_eq!(rows.len(), 4);
        assert!(rows.contains(&("Catalog.X".to_string(), "catver".to_string())));
        assert!(rows.contains(&("Catalog.X.Attribute.Y".to_string(), String::new())));
        assert!(rows.contains(&("CommonModule.M.Module".to_string(), "modver".to_string())));
    }

    #[test]
    fn rows_empty_on_no_metadata() {
        assert!(
            parse_config_dump_info_rows_str("<ConfigDumpInfo><Other/></ConfigDumpInfo>")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn rows_skip_row_without_name() {
        let xml = r#"<ConfigDumpInfo><Metadata id="x" configVersion="v"/><Metadata name="OK" configVersion="okv"/></ConfigDumpInfo>"#;
        let rows = parse_config_dump_info_rows_str(xml).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0], ("OK".to_string(), "okv".to_string()));
    }
}
