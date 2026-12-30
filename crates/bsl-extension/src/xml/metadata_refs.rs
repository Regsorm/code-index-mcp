// Парсеры XML-источников связей метаданных КОНФИГУРАЦИОННОГО уровня, которых
// нет в объектных XML реквизитов (их разбирает `object_attributes`). Дополняют
// граф данных `data_links` рёбрами «объект конфигурации → объект»:
//
//   * `subsystem_content`          — состав подсистемы (Subsystems/**.xml,
//     элемент `<Content><xr:Item>`); рекурсивно по вложенным подсистемам;
//   * `exchange_plan_content`      — состав плана обмена
//     (ExchangePlans/<X>/Ext/Content.xml, `<Item><Metadata>`);
//   * `defined_type_content`       — типы определяемого типа
//     (DefinedTypes/<X>.xml, `<Type><v8:Type>` через `classify_content_type`);
//   * `functional_option_location` — где хранится значение ФО
//     (FunctionalOptions/<X>.xml, `<Location>`).
//
// Права ролей (`Roles/<X>/Ext/Rights.xml`) выносятся в ОТДЕЛЬНУЮ таблицу
// `role_rights` (право — атрибут пары роль↔объект, а не ребро объект↔объект,
// поэтому не в data_links). Парсер прав — здесь же.
//
// Все парсеры event-based (quick_xml), в одном стиле с `object_attributes`,
// чтобы не тянуть DOM-дерево в память для крупных файлов (Content.xml /
// Rights.xml бывают по сотни КБ).

use anyhow::Result;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::path::Path;

use super::object_attributes::classify_content_type;
use super::{general_ref_text, BytesTextExt};

/// Имя тега без namespace-префикса (`xr:Item` → `Item`).
fn local_name(name: &str) -> &str {
    match name.find(':') {
        Some(idx) => &name[idx + 1..],
        None => name,
    }
}

/// Прочитать файл в строку, `Ok(None)` если файла нет.
fn read_to_string_opt(path: &Path) -> Result<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }
    Ok(Some(crate::xml::read_text(path)?))
}

// ── Подсистемы: <Content><xr:Item>Document.X</xr:Item> ─────────────────────

/// Распарсить XML подсистемы → список объектов её состава (канонические
/// `MetaType.Name`, как лежат в `<xr:Item>`). Пустой список, если состава нет.
pub fn parse_subsystem_content_xml(content: &str) -> Result<Vec<String>> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out: Vec<String> = Vec::new();
    // Состав живёт строго внутри <Content>; ChildObjects/прочее игнорируем.
    let mut in_content = false;
    let mut expect_item = false;
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                if local == "Content" {
                    in_content = true;
                } else if in_content && local == "Item" {
                    expect_item = true;
                }
            }
            Ok(Event::Text(t)) => {
                if expect_item {
                    let txt = t.unescape().unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if expect_item {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(e)) => {
                if expect_item {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    if !txt.is_empty() {
                        out.push(txt);
                    }
                    expect_item = false;
                }
                if local_name(&String::from_utf8_lossy(e.name().as_ref())) == "Content" {
                    in_content = false;
                }
            }
            Ok(Event::Empty(_)) => {
                expect_item = false;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "subsystem XML: ошибка парсинга на позиции {}: {}",
                    reader.buffer_position(),
                    e
                ))
            }
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

// ── Планы обмена: <Item><Metadata>Catalog.X</Metadata> ─────────────────────

/// Распарсить Content.xml плана обмена → список объектов состава
/// (`<Item><Metadata>`). `<AutoRecord>` не сохраняется (data_links хранит
/// только факт ребра, без атрибута авторегистрации).
pub fn parse_exchange_plan_content_xml(content: &str) -> Result<Vec<String>> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out: Vec<String> = Vec::new();
    let mut expect_meta = false;
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if local_name(&String::from_utf8_lossy(e.name().as_ref())) == "Metadata" {
                    expect_meta = true;
                }
            }
            Ok(Event::Text(t)) => {
                if expect_meta {
                    let txt = t.unescape().unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if expect_meta {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(_)) => {
                if expect_meta {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    if !txt.is_empty() {
                        out.push(txt);
                    }
                    expect_meta = false;
                }
            }
            Ok(Event::Empty(_)) => {
                expect_meta = false;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "exchange plan content XML: ошибка парсинга на позиции {}: {}",
                    reader.buffer_position(),
                    e
                ))
            }
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

// ── Определяемые типы: <Type><v8:Type>cfg:CatalogRef.X</v8:Type> ───────────

/// Распарсить XML определяемого типа → ссылочные цели (через `classify_content_type`),
/// дедуплицированные и отсортированные. `bool` — `is_universal` цели.
/// Контейнер `<Type>` отличается от элементов `<v8:Type>` по сырому имени
/// (как в `object_attributes`): `raw == "Type"` vs `raw.ends_with(":Type")`.
pub fn parse_defined_type_targets_xml(content: &str) -> Result<Vec<(String, bool)>> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut raw_types: Vec<String> = Vec::new();
    let mut in_type = false;
    let mut expect_value = false;
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let raw = String::from_utf8_lossy(e.name().into_inner());
                if raw == "Type" {
                    in_type = true;
                } else if in_type && (raw.ends_with(":Type") || raw.ends_with(":TypeSet")) {
                    expect_value = true;
                }
            }
            Ok(Event::Text(t)) => {
                if expect_value {
                    let txt = t.unescape().unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if expect_value {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(e)) => {
                if expect_value {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    if !txt.is_empty() {
                        raw_types.push(txt);
                    }
                    expect_value = false;
                }
                if String::from_utf8_lossy(e.name().as_ref()) == "Type" {
                    in_type = false;
                }
            }
            Ok(Event::Empty(_)) => {
                expect_value = false;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "defined type XML: ошибка парсинга на позиции {}: {}",
                    reader.buffer_position(),
                    e
                ))
            }
            _ => {}
        }
        buf.clear();
    }

    let mut targets: Vec<(String, bool)> = raw_types
        .iter()
        .filter_map(|t| classify_content_type(t))
        .collect();
    targets.sort();
    targets.dedup();
    Ok(targets)
}

// ── Функциональные опции: <Location>InformationRegister.X.Resource.Y ───────

/// Извлечь объект хранения значения ФО из `<Location>`. Формат —
/// `<MetaType>.<Name>.<...>` (`Constant.X`, `InformationRegister.X.Resource.Y`);
/// объект = первые два сегмента (`Constant.X` / `InformationRegister.X`).
/// Возвращает `(object, raw_location)` либо `None`, если `<Location>` пуст.
pub fn parse_functional_option_location_xml(content: &str) -> Result<Option<(String, String)>> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut expect_loc = false;
    let mut raw_location: Option<String> = None;
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if local_name(&String::from_utf8_lossy(e.name().as_ref())) == "Location" {
                    expect_loc = true;
                }
            }
            Ok(Event::Text(t)) => {
                if expect_loc {
                    let txt = t.unescape().unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if expect_loc {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(_)) => {
                if expect_loc {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    if !txt.is_empty() {
                        raw_location = Some(txt);
                    }
                    expect_loc = false;
                }
            }
            Ok(Event::Empty(_)) => {
                expect_loc = false;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "functional option XML: ошибка парсинга на позиции {}: {}",
                    reader.buffer_position(),
                    e
                ))
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(raw_location.and_then(|loc| {
        let mut it = loc.splitn(3, '.');
        match (it.next(), it.next()) {
            (Some(kind), Some(name)) if !kind.is_empty() && !name.is_empty() => {
                Some((format!("{}.{}", kind, name), loc))
            }
            _ => None,
        }
    }))
}

// ── Права ролей: <object><name>…</name><right><name>…</name><value>true ─────

/// Явная запись о праве роли на объект.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleRight {
    /// Полное имя объекта (`Document.X`, `Configuration.Y`, `Catalog.Z`).
    pub object_name: String,
    /// Имя права (`Read`, `Insert`, `Posting`, `ThinClient`, …).
    pub right_name: String,
}

#[derive(Debug)]
pub(crate) struct IndexedRoleRight {
    pub object_name: String,
    pub right_name: String,
    pub granted: bool,
    pub restricted: bool,
}

#[derive(Debug, Default)]
pub(crate) struct RoleAccess {
    pub set_for_new_objects: bool,
    pub set_for_attributes_by_default: bool,
    pub independent_rights_of_child_objects: bool,
    pub rights: Vec<IndexedRoleRight>,
    /// Файл разобран не до конца (#138): в `rights` только права до места
    /// ошибки. Пустая валидная роль признака не получает.
    pub incomplete: Option<String>,
}

/// Прочитать настройки роли и явные права, сохраняя только признак RLS.
/// Ошибка разметки и оборванный файл не отбрасывают уже прочитанные права:
/// они возвращаются с признаком `incomplete`.
fn parse_role_access_xml(content: &str) -> Result<RoleAccess> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out = RoleAccess::default();

    let mut depth = 0;
    let mut in_object = None;
    let mut in_right = None;
    let mut cur_object: Option<String> = None;
    let mut cur_right: Option<String> = None;
    let mut cur_value: Option<String> = None;
    let mut restricted = false;

    // Куда направить ближайший текстовый узел.
    #[derive(PartialEq)]
    enum T {
        None,
        ObjName,
        RightName,
        Value,
        ForNewObjects,
        ForAttributes,
        IndependentRights,
    }
    let mut tt = T::None;
    let mut text_depth = 0;
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                let top_level = depth == 2;
                let object_child = in_object == Some(depth - 1);
                let right_child = in_right == Some(depth - 1);
                let field = match local {
                    "setForNewObjects" if top_level => T::ForNewObjects,
                    "setForAttributesByDefault" if top_level => T::ForAttributes,
                    "independentRightsOfChildObjects" if top_level => T::IndependentRights,
                    "object" if top_level => {
                        in_object = Some(depth);
                        cur_object = None;
                        T::None
                    }
                    "right" if object_child => {
                        in_right = Some(depth);
                        cur_right = None;
                        cur_value = None;
                        restricted = false;
                        T::None
                    }
                    "name" if right_child => T::RightName,
                    "name" if object_child => T::ObjName,
                    "value" if right_child => T::Value,
                    "restrictionByCondition" if right_child => {
                        restricted = true;
                        T::None
                    }
                    _ => T::None,
                };
                if field != T::None {
                    tt = field;
                    text_depth = depth;
                }
            }
            Ok(Event::Text(t)) if tt != T::None && depth == text_depth => {
                let txt = t.unescape().unwrap_or_default();
                acc.push_str(&txt);
            }
            Ok(Event::GeneralRef(r)) if tt != T::None && depth == text_depth => {
                acc.push_str(&general_ref_text(&r));
            }
            Ok(Event::End(_)) => {
                if tt != T::None && depth == text_depth {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    match tt {
                        T::ObjName => {
                            if !txt.is_empty() {
                                cur_object = Some(txt);
                            }
                        }
                        T::RightName => {
                            if !txt.is_empty() {
                                cur_right = Some(txt);
                            }
                        }
                        T::Value => cur_value = Some(txt),
                        T::ForNewObjects => out.set_for_new_objects = txt == "true" || txt == "1",
                        T::ForAttributes => {
                            out.set_for_attributes_by_default = txt == "true" || txt == "1"
                        }
                        T::IndependentRights => {
                            out.independent_rights_of_child_objects = txt == "true" || txt == "1"
                        }
                        T::None => {}
                    }
                    tt = T::None;
                }
                if in_right == Some(depth) {
                    if let (
                        Some(object),
                        Some(right),
                        Some(value @ ("true" | "1" | "false" | "0")),
                    ) = (&cur_object, &cur_right, cur_value.as_deref())
                    {
                        out.rights.push(IndexedRoleRight {
                            object_name: object.clone(),
                            right_name: right.clone(),
                            granted: matches!(value, "true" | "1"),
                            restricted,
                        });
                    }
                    in_right = None;
                }
                if in_object == Some(depth) {
                    in_object = None;
                    cur_object = None;
                }
                depth -= 1;
            }
            Ok(Event::Empty(e)) if in_right == Some(depth) => {
                restricted |= local_name(&String::from_utf8_lossy(e.name().as_ref()))
                    == "restrictionByCondition";
            }
            Ok(Event::Eof) => {
                if depth != 0 {
                    out.incomplete = Some(format!(
                        "файл прав оборван: не закрыто элементов — {depth}, права после обрыва не прочитаны"
                    ));
                } else if content.trim().is_empty() {
                    out.incomplete = Some("файл прав пуст".to_owned());
                }
                break;
            }
            Err(e) => {
                out.incomplete = Some(format!(
                    "ошибка разметки на позиции {}: {}; права после ошибки не прочитаны",
                    reader.buffer_position(),
                    e
                ));
                break;
            }
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

// ── Файловые обёртки ───────────────────────────────────────────────────────

pub fn parse_subsystem_content_file(path: &Path) -> Result<Vec<String>> {
    match read_to_string_opt(path)? {
        Some(c) => parse_subsystem_content_xml(&c),
        None => Ok(Vec::new()),
    }
}

pub fn parse_exchange_plan_content_file(path: &Path) -> Result<Vec<String>> {
    match read_to_string_opt(path)? {
        Some(c) => parse_exchange_plan_content_xml(&c),
        None => Ok(Vec::new()),
    }
}

pub fn parse_defined_type_targets_file(path: &Path) -> Result<Vec<(String, bool)>> {
    match read_to_string_opt(path)? {
        Some(c) => parse_defined_type_targets_xml(&c),
        None => Ok(Vec::new()),
    }
}

pub fn parse_functional_option_location_file(path: &Path) -> Result<Option<(String, String)>> {
    match read_to_string_opt(path)? {
        Some(c) => parse_functional_option_location_xml(&c),
        None => Ok(None),
    }
}

/// W1: извлечь СОСТАВ функциональной опции из `<Content>` —
/// канонические имена включаемых объектов (`<xr:Object>Document.X</xr:Object>`).
/// Реквизиты в составе (`Catalog.X.Attribute.Y`) усечь до объекта нельзя —
/// отдаём как есть (потребитель видит точную гранулярность включения).
pub fn parse_functional_option_content_xml(content: &str) -> Result<Vec<String>> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut in_content = false;
    let mut expect_obj = false;
    let mut out: Vec<String> = Vec::new();
    let mut acc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let local = local_name(&raw);
                if local == "Content" {
                    in_content = true;
                } else if in_content && local == "Object" {
                    expect_obj = true;
                }
            }
            Ok(Event::Text(t)) => {
                if expect_obj {
                    let txt = t.unescape().unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if expect_obj {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::End(e)) => {
                if expect_obj {
                    let txt = std::mem::take(&mut acc).trim().to_string();
                    if !txt.is_empty() {
                        out.push(txt);
                    }
                    expect_obj = false;
                }
                if local_name(&String::from_utf8_lossy(e.name().as_ref())) == "Content" {
                    in_content = false;
                }
            }
            Ok(Event::Empty(_)) => {
                expect_obj = false;
                acc.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "functional option XML: ошибка парсинга на позиции {}: {}",
                    reader.buffer_position(),
                    e
                ))
            }
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

/// Файловая обёртка `parse_functional_option_content_xml`.
pub fn parse_functional_option_content_file(path: &Path) -> Result<Vec<String>> {
    match read_to_string_opt(path)? {
        Some(c) => parse_functional_option_content_xml(&c),
        None => Ok(Vec::new()),
    }
}

pub(crate) fn parse_role_access_file(path: &Path) -> Result<Option<RoleAccess>> {
    match read_to_string_opt(path)? {
        Some(c) => parse_role_access_xml(&c).map(Some),
        None => Ok(None),
    }
}

/// Явно выданные права без настроек и условий, совместимо с прежним API:
/// неполный разбор здесь, как и прежде, — ошибка.
pub fn parse_role_rights_xml(content: &str) -> Result<Vec<RoleRight>> {
    let access = parse_role_access_xml(content)?;
    if let Some(reason) = access.incomplete {
        return Err(anyhow::anyhow!("role rights XML: {reason}"));
    }
    Ok(access
        .rights
        .into_iter()
        .filter(|right| right.granted)
        .map(|right| RoleRight {
            object_name: right.object_name,
            right_name: right.right_name,
        })
        .collect())
}

pub fn parse_role_rights_file(path: &Path) -> Result<Vec<RoleRight>> {
    match read_to_string_opt(path)? {
        Some(content) => parse_role_rights_xml(&content),
        None => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsystem_content_collects_items() {
        let xml = r#"<?xml version="1.0"?>
<MetaDataObject xmlns:xr="x" xmlns:xsi="y">
  <Subsystem uuid="s1">
    <Properties>
      <Name>CRM</Name>
      <Content>
        <xr:Item xsi:type="xr:MDObjectRef">Document.РассылкаКлиентам</xr:Item>
        <xr:Item xsi:type="xr:MDObjectRef">Catalog.Претензии</xr:Item>
      </Content>
    </Properties>
    <ChildObjects/>
  </Subsystem>
</MetaDataObject>"#;
        let items = parse_subsystem_content_xml(xml).unwrap();
        assert_eq!(
            items,
            vec![
                "Document.РассылкаКлиентам".to_string(),
                "Catalog.Претензии".to_string()
            ]
        );
    }

    /// Сущность внутри элемента состава не должна делить его на два значения;
    /// раскрытый знак и окружающие пробелы сохраняются в одной строке.
    #[test]
    fn сущность_в_составе_подсистемы_сохраняется() {
        let xml = r#"<MetaDataObject xmlns:xr="x"><Subsystem><Properties><Content>
          <xr:Item>Document.Счёт &lt; Оплата</xr:Item>
        </Content></Properties></Subsystem></MetaDataObject>"#;
        assert_eq!(
            parse_subsystem_content_xml(xml).unwrap(),
            vec!["Document.Счёт < Оплата".to_string()]
        );
    }

    #[test]
    fn subsystem_without_content_empty() {
        let xml = r#"<MetaDataObject><Subsystem><Properties><Name>X</Name>
          <Content/></Properties><ChildObjects/></Subsystem></MetaDataObject>"#;
        assert!(parse_subsystem_content_xml(xml).unwrap().is_empty());
    }

    #[test]
    fn functional_option_content_collects_objects() {
        // W1: <Content> ФО — включаемые объекты (и реквизиты — как есть).
        let xml = r#"<?xml version="1.0"?>
<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable">
  <FunctionalOption><Properties><Name>ИспользоватьЛимиты</Name>
    <Location>Constant.ИспользоватьЛимиты</Location>
    <Content>
      <xr:Object>Document.ЛимитыРасходаДенежныхСредств</xr:Object>
      <xr:Object>AccumulationRegister.ЛимитыРасходаДенежныхСредств</xr:Object>
      <xr:Object>Document.ЗаявкаНаРасходованиеДенежныхСредств.Attribute.СверхЛимита</xr:Object>
    </Content>
  </Properties></FunctionalOption>
</MetaDataObject>"#;
        let items = parse_functional_option_content_xml(xml).unwrap();
        assert_eq!(
            items,
            vec![
                "Document.ЛимитыРасходаДенежныхСредств".to_string(),
                "AccumulationRegister.ЛимитыРасходаДенежныхСредств".to_string(),
                "Document.ЗаявкаНаРасходованиеДенежныхСредств.Attribute.СверхЛимита".to_string(),
            ]
        );
        // Пустой состав — пустой список.
        let empty = r#"<MetaDataObject><FunctionalOption><Properties><Name>ФО</Name>
          <Location>Constant.ФО</Location><Content/></Properties></FunctionalOption></MetaDataObject>"#;
        assert!(parse_functional_option_content_xml(empty)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn exchange_plan_content_collects_metadata() {
        let xml = r#"<?xml version="1.0"?>
<ExchangePlanContent xmlns="z">
  <Item><Metadata>Catalog.ВариантыОтчетов</Metadata><AutoRecord>Deny</AutoRecord></Item>
  <Item><Metadata>Catalog.Партнеры</Metadata><AutoRecord>Allow</AutoRecord></Item>
</ExchangePlanContent>"#;
        let items = parse_exchange_plan_content_xml(xml).unwrap();
        assert_eq!(
            items,
            vec![
                "Catalog.ВариантыОтчетов".to_string(),
                "Catalog.Партнеры".to_string()
            ]
        );
    }

    #[test]
    fn defined_type_targets_classified_and_deduped() {
        let xml = r#"<?xml version="1.0"?>
<MetaDataObject xmlns:v8="c">
  <DefinedType uuid="d1">
    <InternalInfo>
      <xr:GeneratedType name="DefinedType.X" category="DefinedType">
        <xr:TypeId>abc</xr:TypeId>
      </xr:GeneratedType>
    </InternalInfo>
    <Properties>
      <Name>X</Name>
      <Type>
        <v8:Type>cfg:CatalogRef.Пользователи</v8:Type>
        <v8:Type>cfg:CatalogRef.Пользователи</v8:Type>
        <v8:Type>cfg:EnumRef.ВидыДат</v8:Type>
        <v8:Type>xs:string</v8:Type>
      </Type>
    </Properties>
  </DefinedType>
</MetaDataObject>"#;
        let t = parse_defined_type_targets_xml(xml).unwrap();
        // Дедуп Пользователи, примитив xs:string отброшен, GeneratedType не тип.
        assert_eq!(
            t,
            vec![
                ("Catalog.Пользователи".to_string(), false),
                ("Enum.ВидыДат".to_string(), false),
            ]
        );
        // Объекты, наборы записей и вид целиком — тоже состав типа.
        let xml = xml.replace(
            "<v8:Type>cfg:EnumRef.ВидыДат</v8:Type>",
            "<v8:Type>cfg:CatalogObject.Склады</v8:Type>
             <v8:Type>cfg:InformationRegisterRecordSet.Цены</v8:Type>
             <v8:Type>cfg:ConstantValueManager.Валюта</v8:Type>
             <v8:TypeSet>cfg:DocumentObject</v8:TypeSet>
             <v8:TypeSet>cfg:DefinedType.Другой</v8:TypeSet>
             <v8:Type>cfg:ConstantsSet</v8:Type>",
        );
        let found = |to: &str, universal| (to.to_string(), universal);
        assert_eq!(
            parse_defined_type_targets_xml(&xml).unwrap(),
            [
                found("*DefinedType.Другой", true),
                found("*DocumentObject", true),
                found("Catalog.Пользователи", false),
                found("Catalog.Склады", false),
                found("Constant.Валюта", false),
                found("InformationRegister.Цены", false),
            ]
        );
    }

    #[test]
    fn functional_option_location_parsed() {
        let xml = r#"<MetaDataObject><FunctionalOption><Properties>
          <Name>ВариантыВерсионированияОбъектов</Name>
          <Location>InformationRegister.НастройкиВерсионированияОбъектов.Resource.Вариант</Location>
          <Content/></Properties></FunctionalOption></MetaDataObject>"#;
        let r = parse_functional_option_location_xml(xml).unwrap().unwrap();
        assert_eq!(r.0, "InformationRegister.НастройкиВерсионированияОбъектов");
        assert!(r.1.ends_with("Resource.Вариант"));
    }

    #[test]
    fn functional_option_constant_location() {
        let xml = r#"<MetaDataObject><FunctionalOption><Properties>
          <Location>Constant.ИспользоватьСкладскойУчет</Location>
          </Properties></FunctionalOption></MetaDataObject>"#;
        let r = parse_functional_option_location_xml(xml).unwrap().unwrap();
        assert_eq!(r.0, "Constant.ИспользоватьСкладскойУчет");
    }

    #[test]
    fn functional_option_empty_location() {
        let xml = r#"<MetaDataObject><FunctionalOption><Properties>
          <Location/></Properties></FunctionalOption></MetaDataObject>"#;
        assert!(parse_functional_option_location_xml(xml).unwrap().is_none());
    }

    #[test]
    fn role_rights_only_granted() {
        let xml = r#"<?xml version="1.0"?>
<Rights xmlns="r">
  <setForNewObjects>false</setForNewObjects>
  <object>
    <name>Document.РеализацияТоваровУслуг</name>
    <right><name>Read</name><value>true</value></right>
    <right><name>Insert</name><value>false</value></right>
    <right><name>Posting</name><value>true</value></right>
  </object>
  <object>
    <name>Catalog.Контрагенты</name>
    <right><name>Read</name><value>true</value></right>
  </object>
</Rights>"#;
        let rr = parse_role_rights_xml(xml).unwrap();
        assert_eq!(
            rr,
            vec![
                RoleRight {
                    object_name: "Document.РеализацияТоваровУслуг".to_string(),
                    right_name: "Read".to_string()
                },
                RoleRight {
                    object_name: "Document.РеализацияТоваровУслуг".to_string(),
                    right_name: "Posting".to_string()
                },
                RoleRight {
                    object_name: "Catalog.Контрагенты".to_string(),
                    right_name: "Read".to_string()
                },
            ]
        );
    }
}
