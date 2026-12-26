/// Парсер XML-выгрузок 1С:Предприятие.
/// Использует событийный (SAX-подобный) парсинг через quick-xml
/// без tree-sitter — XML-грамматика не нужна, структура предсказуема.
use anyhow::Result;
use quick_xml::events::{BytesRef, Event};
use quick_xml::Reader;

use super::types::{sha256_hex, ParseResult, ParsedClass, ParsedVariable};
use super::LanguageParser;

/// Парсер XML-файлов выгрузок конфигурации 1С
pub struct Xml1CParser;

/// Известные типы объектов метаданных 1С.
///
/// По этому списку XML выгрузки признаётся файлом объекта: тип распознан —
/// файл разбирается в структуру (класс объекта, реквизиты, табличные части,
/// номера строк) и попадает в кодовый индекс; тип неизвестен — файл остаётся
/// обычным текстом, без структуры и координат.
///
/// Список ПОЛНЫЙ по типам верхнего уровня и обязан совпадать с
/// `bsl_extension::xml::configuration::KNOWN_META_TYPES` — за этим следит тест
/// `known_meta_types_match_core` в расширении. До 0.51.0 здесь было 18 типов
/// из сорока пяти, и роли, определяемые типы, HTTP-сервисы, общие формы в
/// универсальный индекс не попадали вовсе (в УТ — 2 347 файлов ролей без
/// единого символа).
pub const METADATA_TYPES: &[&str] = &[
    "Subsystem",
    "Catalog",
    "Document",
    "Enum",
    "Constant",
    "InformationRegister",
    "AccumulationRegister",
    "AccountingRegister",
    "CalculationRegister",
    "DataProcessor",
    "Report",
    "CommonModule",
    "ChartOfCharacteristicTypes",
    "ChartOfAccounts",
    "ChartOfCalculationTypes",
    "ExchangePlan",
    "BusinessProcess",
    "Task",
    "DocumentJournal",
    "FilterCriterion",
    "EventSubscription",
    "ScheduledJob",
    "FunctionalOption",
    "FunctionalOptionsParameter",
    "DefinedType",
    "CommonAttribute",
    "DocumentNumerator",
    "StyleItem",
    "SettingsStorage",
    "WSReference",
    "WebService",
    "HTTPService",
    "Style",
    "Language",
    "SessionParameter",
    "Role",
    "CommonForm",
    "CommonCommand",
    "CommandGroup",
    "CommonTemplate",
    "CommonPicture",
    "XDTOPackage",
    "Sequence",
    "Bot",
    "ExternalDataSource",
];

/// Текст ссылки на сущность — события `Event::GeneralRef`.
///
/// С quick-xml 0.38 сущности внутри текста (`&amp;`, `&lt;`, `&#38;`) больше
/// не входят в `Event::Text`, а приходят отдельным событием между двумя
/// текстовыми. Разборщик, который его не ловит, молча теряет символ: выражение
/// СКД `Код в (&amp;Параметр)` превращалось в `Код в (Параметр)`. Стандартные
/// имена и числовые ссылки раскрываются; незнакомая сущность возвращается как
/// была — `&имя;` — чтобы текст хотя бы не искажался молча.
pub fn general_ref_text(r: &BytesRef<'_>) -> String {
    if let Ok(Some(ch)) = r.resolve_char_ref() {
        return ch.to_string();
    }
    let name = r.decode().unwrap_or_default();
    match name.as_ref() {
        "amp" => "&".to_string(),
        "lt" => "<".to_string(),
        "gt" => ">".to_string(),
        "quot" => "\"".to_string(),
        "apos" => "'".to_string(),
        other => format!("&{other};"),
    }
}

impl Default for Xml1CParser {
    fn default() -> Self {
        Self::new()
    }
}

impl Xml1CParser {
    pub fn new() -> Self {
        Xml1CParser
    }
}

impl LanguageParser for Xml1CParser {
    fn language_name(&self) -> &str {
        "xml_1c"
    }

    fn file_extensions(&self) -> &[&str] {
        // Не регистрируем в ParserRegistry — вызов только через indexer напрямую
        &["xml"]
    }

    fn parse(&self, source: &str, file_path: &str) -> Result<ParseResult> {
        parse_xml_1c(source, file_path)
    }
}

/// Проверить, является ли содержимое файла выгрузкой 1С.
/// Ищем тег <MetaDataObject в первых 500 байтах — быстрая проверка без полного парсинга.
fn is_1c_xml(source: &str) -> bool {
    // Безопасная обрезка по границе символов UTF-8
    let end = source.len().min(500);
    let safe_end = source.floor_char_boundary(end);
    let probe = &source[..safe_end];
    probe.contains("<MetaDataObject")
}

/// Подписи объекта, кроме основной. Лежат в тексте записи, чтобы `search_class` находил
/// объект по подписи на любом языке, а не только на русском.
fn other_labels(labels: &[String], main: Option<&str>) -> String {
    let other: Vec<&str> = labels
        .iter()
        .map(String::as_str)
        .filter(|label| Some(*label) != main)
        .collect();
    other.join("\n")
}

// Для проверки Properties/Name и языка подписи важны только эти имена и глубина.
#[derive(Debug, PartialEq, Eq)]
enum Tag {
    Properties,
    Name,
    Lang,
    Other,
}

/// Контекст парсинга — отслеживает текущее положение в дереве XML
#[derive(Debug, Default)]
struct ParseContext {
    /// Стек тегов (имена без namespace-префикса)
    tag_stack: Vec<Tag>,
    /// Тип объекта метаданных ("Catalog", "Document", и т.д.)
    object_type: Option<String>,
    /// Имя объекта метаданных (из <Name> внутри корневых <Properties>)
    object_name: Option<String>,
    /// Синоним объекта (из <v8:content> внутри <Synonym>)
    object_synonym: Option<String>,
    /// Флаг: мы внутри тега <Properties>
    in_properties: bool,
    /// Глубина вложенности Properties (Properties могут быть вложены)
    properties_depth: usize,
    /// Флаг: мы внутри тега <Attribute>
    in_attribute: bool,
    /// Глубина вложенности Attribute
    attribute_depth: usize,
    /// Флаг: мы внутри тега <TabularSection>
    in_tabular_section: bool,
    /// Имя текущей табличной части
    tabular_section_name: Option<String>,
    /// Флаг: мы внутри тега <Form>
    in_form: bool,
    /// Имя текущей формы
    form_name: Option<String>,
    /// Флаг: мы внутри <Synonym> самого объекта
    in_synonym: bool,
    /// Подписи объекта на всех языках, по одной в строке
    object_labels: Vec<String>,
    /// Язык подписи, которая сейчас читается (из <v8:lang>)
    synonym_lang: String,
    /// Флаг: мы ищем content синонима (следующий <v8:content>)
    reading_synonym: bool,
    /// Имя текущего реквизита (пока собирается)
    current_attribute_name: Option<String>,
    /// Флаг: корневые <Properties> объекта ещё не прочитаны
    root_properties_done: bool,
    /// Строка, на которой открылся текущий <Attribute> верхнего уровня
    attribute_start_line: usize,
    /// Строка, на которой открылась текущая <TabularSection>
    tabular_start_line: usize,
    /// Строка, на которой открылась текущая <Form>
    form_start_line: usize,
}

impl ParseContext {
    /// Проверить: находимся ли в цепочке тегов Properties > Name
    fn in_properties_name(&self) -> bool {
        self.tag_stack.ends_with(&[Tag::Properties, Tag::Name])
    }
}

/// Сколько переводов строк в срезе байтов.
fn count_newlines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| b == b'\n').count()
}

/// Нормализовать имя тега: убрать namespace-префикс (например, "v8:item" → "item")
fn strip_ns(tag: &str) -> &str {
    if let Some(pos) = tag.rfind(':') {
        &tag[pos + 1..]
    } else {
        tag
    }
}

fn apply_element_text(
    text: &str,
    line: usize,
    ctx: &mut ParseContext,
    classes: &mut Vec<ParsedClass>,
    variables: &mut Vec<ParsedVariable>,
) {
    let _ = line;
    // <v8:content> внутри Synonym — синоним объекта
    if text.is_empty() {
        // нечего разбирать
    } else if ctx.in_synonym && ctx.tag_stack.last() == Some(&Tag::Lang) {
        ctx.synonym_lang = text.to_string();
    } else if ctx.reading_synonym {
        ctx.object_labels.push(text.to_string());
        // Русская подпись главнее, иначе первая непустая.
        if ctx.object_synonym.is_none() || ctx.synonym_lang == "ru" {
            ctx.object_synonym = Some(text.to_string());
        }
    }
    // <Name> внутри <Properties>
    else if ctx.in_properties_name() {
        if ctx.in_attribute && ctx.attribute_depth > 0 {
            // Имя реквизита (самого верхнего уровня — depth == 1)
            if ctx.attribute_depth == 1 && ctx.current_attribute_name.is_none() {
                ctx.current_attribute_name = Some(text.to_string());
            }
        } else if ctx.in_tabular_section && ctx.tabular_section_name.is_none() {
            // Имя табличной части
            let ts_name = text.to_string();
            // Сохраняем табличную часть как класс
            classes.push(ParsedClass {
                name: format!("ТабличнаяЧасть.{}", ts_name),
                line_start: ctx.tabular_start_line,
                line_end: ctx.tabular_start_line,
                bases: Some("TabularSection".to_string()),
                docstring: None,
                body: String::new(),
                node_hash: sha256_hex(&format!("tabular_section:{}", ts_name)),
            });
            ctx.tabular_section_name = Some(ts_name);
        } else if ctx.in_form && ctx.form_name.is_none() {
            // Имя формы
            ctx.form_name = Some(text.to_string());
        } else if ctx.object_type.is_some()
            && ctx.object_name.is_none()
            && !ctx.in_attribute
            && !ctx.in_tabular_section
        {
            // Имя корневого объекта метаданных
            ctx.object_name = Some(text.to_string());
        }
    }
    let _ = variables;
}

/// Основная функция парсинга XML-выгрузки 1С
fn parse_xml_1c(source: &str, _file_path: &str) -> Result<ParseResult> {
    // Быстрая предварительная проверка
    if !is_1c_xml(source) {
        return Ok(ParseResult {
            functions: vec![],
            classes: vec![],
            imports: vec![],
            calls: vec![],
            variables: vec![],
            lines_total: source.lines().count(),
            incomplete: None,
        });
    }

    let mut classes: Vec<ParsedClass> = vec![];
    let mut variables: Vec<ParsedVariable> = vec![];
    let lines_total = source.lines().count();

    let mut reader = Reader::from_str(source);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut acc = String::new();
    let mut acc_line: usize = 1;

    let mut ctx = ParseContext::default();
    let source_bytes = source.as_bytes();
    // Номер строки текущего события и байтовая позиция, до которой счётчик уже
    // досчитан. `buffer_position` даёт смещение в БАЙТАХ — номером строки оно не
    // является, поэтому переводы строк считаем по исходному тексту нарастающим итогом.
    let mut current_line: usize = 1;
    let mut counted_upto: usize = 0;

    loop {
        let ev = reader.read_event_into(&mut buf);
        // Счётчик двигаем ПОСЛЕ чтения: ридер стоит на конце разобранного тега,
        // поэтому для однострочного тега (обычный случай в выгрузках 1С) это и есть
        // его собственная строка.
        let pos = (reader.buffer_position() as usize).min(source_bytes.len());
        if pos > counted_upto {
            current_line += count_newlines(&source_bytes[counted_upto..pos]);
            counted_upto = pos;
        }

        match ev {
            Ok(Event::Start(ref e)) => {
                // Получаем имя тега без namespace
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let tag = strip_ns(&raw);
                ctx.tag_stack.push(match tag {
                    "Name" => Tag::Name,
                    "Properties" => Tag::Properties,
                    "lang" => Tag::Lang,
                    _ => Tag::Other,
                });

                match tag {
                    t if METADATA_TYPES.contains(&t) => {
                        // Встретили тип объекта метаданных
                        if ctx.object_type.is_none() {
                            ctx.object_type = Some(t.to_string());
                        }
                    }
                    "Properties" => {
                        ctx.in_properties = true;
                        ctx.properties_depth += 1;
                    }
                    "Attribute" => {
                        ctx.in_attribute = true;
                        ctx.attribute_depth += 1;
                        // Сбрасываем имя реквизита при входе
                        if ctx.attribute_depth == 1 {
                            ctx.current_attribute_name = None;
                            ctx.attribute_start_line = current_line;
                        }
                    }
                    "TabularSection" => {
                        if !ctx.in_tabular_section {
                            ctx.in_tabular_section = true;
                            ctx.tabular_section_name = None;
                            ctx.tabular_start_line = current_line;
                        }
                    }
                    "Form" => {
                        ctx.in_form = true;
                        ctx.form_name = None;
                        ctx.form_start_line = current_line;
                    }
                    // У стандартных реквизитов объекта подписи свои, они лежат глубже.
                    "Synonym" => {
                        ctx.in_synonym = ctx.tag_stack.ends_with(&[Tag::Properties, Tag::Other]);
                    }
                    // <v8:content> внутри Synonym — читаем синоним объекта
                    "content" if ctx.in_synonym && !ctx.root_properties_done => {
                        ctx.reading_synonym = true;
                    }
                    _ => {}
                }
            }

            Ok(Event::End(ref e)) => {
                let text = acc.trim();
                if !text.is_empty() {
                    apply_element_text(text, acc_line, &mut ctx, &mut classes, &mut variables);
                }
                acc.clear();
                let raw = String::from_utf8_lossy(e.name().into_inner());
                let tag = strip_ns(&raw);

                match tag {
                    "Properties" => {
                        if ctx.properties_depth > 0 {
                            ctx.properties_depth -= 1;
                        }
                        if ctx.properties_depth == 0 {
                            ctx.in_properties = false;
                            // Если объект не имеет имени ещё — пометим корневые Properties прочитанными
                            if ctx.object_name.is_some() {
                                ctx.root_properties_done = true;
                            }
                        }
                    }
                    "Attribute" => {
                        if ctx.attribute_depth > 0 {
                            ctx.attribute_depth -= 1;
                        }
                        if ctx.attribute_depth == 0 {
                            // Сохраняем реквизит
                            if let Some(attr_name) = ctx.current_attribute_name.take() {
                                let parent = if let Some(ref ts) = ctx.tabular_section_name {
                                    Some(ts.clone())
                                } else {
                                    ctx.object_name.clone()
                                };
                                variables.push(ParsedVariable {
                                    name: attr_name,
                                    value: parent,
                                    line: ctx.attribute_start_line,
                                });
                            }
                            ctx.in_attribute = false;
                        }
                    }
                    "TabularSection" => {
                        ctx.in_tabular_section = false;
                        ctx.tabular_section_name = None;
                    }
                    "Form" => {
                        // Сохраняем форму как переменную
                        if let Some(form_name) = ctx.form_name.take() {
                            variables.push(ParsedVariable {
                                name: format!("Форма.{}", form_name),
                                value: ctx.object_name.clone(),
                                line: ctx.form_start_line,
                            });
                        }
                        ctx.in_form = false;
                    }
                    "Synonym" => {
                        ctx.in_synonym = false;
                        ctx.reading_synonym = false;
                    }
                    "content" => {
                        ctx.reading_synonym = false;
                    }
                    _ => {}
                }

                ctx.tag_stack.pop();
            }

            Ok(Event::Text(ref e)) => {
                if acc.is_empty() {
                    acc_line = current_line;
                }
                if let Ok(decoded) = e.xml10_content() {
                    if let Ok(text) = quick_xml::escape::unescape(&decoded) {
                        acc.push_str(&text);
                    }
                }
            }

            Ok(Event::GeneralRef(ref r)) => {
                if acc.is_empty() {
                    acc_line = current_line;
                }
                acc.push_str(&general_ref_text(r));
            }

            Ok(Event::Empty(_)) => {
                acc.clear();
            }

            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }

        buf.clear();
    }

    // Если нашли объект — добавляем его как класс
    if let Some(obj_type) = ctx.object_type {
        if let Some(obj_name) = ctx.object_name {
            let node_hash = sha256_hex(&format!("{}:{}", obj_type, obj_name));
            classes.insert(
                0,
                ParsedClass {
                    name: obj_name.clone(),
                    line_start: 1,
                    line_end: lines_total,
                    bases: Some(obj_type),
                    body: other_labels(&ctx.object_labels, ctx.object_synonym.as_deref()),
                    docstring: ctx.object_synonym,
                    node_hash: node_hash.clone(),
                },
            );

            return Ok(ParseResult {
                functions: vec![],
                classes,
                imports: vec![],
                calls: vec![],
                variables,
                lines_total,
                incomplete: None,
            });
        }
    }

    // Тег MetaDataObject есть, но структура не распознана — отдаём что нашли
    Ok(ParseResult {
        functions: vec![],
        classes,
        imports: vec![],
        calls: vec![],
        variables,
        lines_total,
        incomplete: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::LanguageParser;

    #[test]
    fn test_parse_catalog_xml() {
        let source = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
    <Catalog uuid="123">
        <Properties>
            <Name>Контрагенты</Name>
            <Synonym>
                <v8:item>
                    <v8:lang>ru</v8:lang>
                    <v8:content>Контрагенты</v8:content>
                </v8:item>
            </Synonym>
        </Properties>
        <ChildObjects>
            <Attribute uuid="a1">
                <Properties>
                    <Name>ИНН</Name>
                </Properties>
            </Attribute>
            <Attribute uuid="a2">
                <Properties>
                    <Name>КПП</Name>
                </Properties>
            </Attribute>
            <TabularSection uuid="t1">
                <Properties>
                    <Name>КонтактнаяИнформация</Name>
                </Properties>
                <ChildObjects>
                    <Attribute uuid="ta1">
                        <Properties>
                            <Name>Тип</Name>
                        </Properties>
                    </Attribute>
                </ChildObjects>
            </TabularSection>
        </ChildObjects>
    </Catalog>
</MetaDataObject>"#;
        let parser = Xml1CParser;
        let result = parser.parse(source, "Catalogs/Контрагенты.xml").unwrap();

        // Объект метаданных
        assert!(
            result
                .classes
                .iter()
                .any(|c| c.name == "Контрагенты" && c.bases == Some("Catalog".to_string())),
            "Должен быть класс Контрагенты с базой Catalog, найдено: {:?}",
            result.classes
        );
        // Полнота списка типов: роль, определяемый тип, HTTP-сервис и общая
        // форма — такие же объекты конфигурации. До 0.51.0 их тип не значился
        // известным, файл оставался текстом и не имел ни символов, ни координат
        // (в УТ — 2 347 файлов ролей и 434 определяемых типа).
        for (kind, name) in [
            ("Role", "ЧтениеСделок"),
            ("DefinedType", "Адресат"),
            ("HTTPService", "ОбменДанными"),
            ("CommonForm", "ФормаНастроек"),
            ("StyleItem", "ЦветПросроченной"),
        ] {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns:v8="http://v8.1c.ru/8.1/data/core">
    <{kind} uuid="u1">
        <Properties><Name>{name}</Name></Properties>
        <ChildObjects/>
    </{kind}>
</MetaDataObject>"#
            );
            let res = parser.parse(&xml, "x.xml").unwrap();
            assert!(
                res.classes.iter().any(|c| c.name == name),
                "объект типа {} должен распознаваться, получено: {:?}",
                kind,
                res.classes
            );
        }

        // Реквизиты
        assert!(
            result.variables.iter().any(|v| v.name == "ИНН"),
            "Должен быть реквизит ИНН, найдено: {:?}",
            result.variables
        );
        assert!(
            result.variables.iter().any(|v| v.name == "КПП"),
            "Должен быть реквизит КПП, найдено: {:?}",
            result.variables
        );

        // Табличная часть
        assert!(
            result
                .classes
                .iter()
                .any(|c| c.name.contains("КонтактнаяИнформация")),
            "Должна быть табличная часть КонтактнаяИнформация, найдено: {:?}",
            result.classes
        );
    }

    /// Сущность внутри синонима приходит отдельным событием; docstring класса
    /// должен содержать целую строку с сохранёнными пробелами.
    #[test]
    fn сущность_в_синониме_объекта_сохраняется() {
        let source = r#"<MetaDataObject xmlns:v8="v"><Catalog><Properties>
          <Name>Партнёры</Name><Synonym><v8:item><v8:lang>ru</v8:lang>
          <v8:content>Отдел &amp; Партнёры</v8:content></v8:item></Synonym>
        </Properties></Catalog></MetaDataObject>"#;
        let result = Xml1CParser::new()
            .parse(source, "Catalogs/Партнёры.xml")
            .unwrap();
        assert_eq!(
            result.classes[0].docstring.as_deref(),
            Some("Отдел & Партнёры")
        );
    }

    /// Подпись объекта русская, даже если первой записана другая. Подпись
    /// стандартного реквизита ей не достаётся.
    #[test]
    fn test_object_synonym_prefers_russian() {
        let label = |lang: &str, text: &str| {
            format!("<v8:item><v8:lang>{lang}</v8:lang><v8:content>{text}</v8:content></v8:item>")
        };
        let docstring = |labels: &str| {
            let source = format!(
                r#"<MetaDataObject xmlns:v8="v" xmlns:xr="x"><Catalog><Properties>
                <Name>Товары</Name><Synonym>{labels}</Synonym><StandardAttributes>
                <xr:StandardAttribute name="Code"><xr:Synonym>{}</xr:Synonym></xr:StandardAttribute>
                </StandardAttributes></Properties></Catalog></MetaDataObject>"#,
                label("ru", "Код"),
            );
            let result = Xml1CParser::new()
                .parse(&source, "Catalogs/Товары.xml")
                .unwrap();
            let object = &result.classes[0];
            (object.docstring.clone(), object.body.clone())
        };
        let found = |text: &str, other: &str| (Some(text.to_string()), other.to_string());
        let (en, ru, de) = (
            label("en", "Goods"),
            label("ru", "Товары и услуги"),
            label("de", "Waren"),
        );
        assert_eq!(
            docstring(&format!("{en}{ru}{de}")),
            found("Товары и услуги", "Goods\nWaren")
        );
        assert_eq!(docstring(&en), found("Goods", ""));
        assert_eq!(docstring(""), (None, String::new()));
    }

    #[test]
    fn test_non_1c_xml_returns_empty() {
        let source = r#"<?xml version="1.0"?><root><item>test</item></root>"#;
        let parser = Xml1CParser;
        let result = parser.parse(source, "test.xml").unwrap();
        assert!(
            result.classes.is_empty(),
            "Обычный XML должен дать пустые классы"
        );
        assert!(
            result.variables.is_empty(),
            "Обычный XML должен дать пустые переменные"
        );
    }

    #[test]
    fn test_parse_document_xml() {
        let source = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
    <Document uuid="d1">
        <Properties>
            <Name>РеализацияТоваров</Name>
        </Properties>
        <ChildObjects>
            <Attribute uuid="a1">
                <Properties><Name>Контрагент</Name></Properties>
            </Attribute>
        </ChildObjects>
    </Document>
</MetaDataObject>"#;
        let parser = Xml1CParser;
        let result = parser
            .parse(source, "Documents/РеализацияТоваров.xml")
            .unwrap();
        assert!(
            result
                .classes
                .iter()
                .any(|c| c.name == "РеализацияТоваров" && c.bases == Some("Document".to_string())),
            "Должен быть класс РеализацияТоваров с базой Document"
        );
        assert!(
            result.variables.iter().any(|v| v.name == "Контрагент"),
            "Должен быть реквизит Контрагент"
        );
    }

    #[test]
    fn test_parse_information_register() {
        let source = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
    <InformationRegister uuid="ir1">
        <Properties>
            <Name>КурсыВалют</Name>
        </Properties>
        <ChildObjects>
            <Attribute uuid="a1">
                <Properties><Name>Курс</Name></Properties>
            </Attribute>
            <Attribute uuid="a2">
                <Properties><Name>Кратность</Name></Properties>
            </Attribute>
        </ChildObjects>
    </InformationRegister>
</MetaDataObject>"#;
        let parser = Xml1CParser;
        let result = parser
            .parse(source, "InformationRegisters/КурсыВалют.xml")
            .unwrap();
        assert!(
            result
                .classes
                .iter()
                .any(|c| c.name == "КурсыВалют"
                    && c.bases == Some("InformationRegister".to_string())),
            "Должен быть класс КурсыВалют с базой InformationRegister"
        );
        assert!(result.variables.iter().any(|v| v.name == "Курс"));
        assert!(result.variables.iter().any(|v| v.name == "Кратность"));
    }

    #[test]
    fn test_parse_common_module() {
        let source = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
    <CommonModule uuid="cm1">
        <Properties>
            <Name>ОбщегоНазначения</Name>
        </Properties>
    </CommonModule>
</MetaDataObject>"#;
        let parser = Xml1CParser;
        let result = parser
            .parse(source, "CommonModules/ОбщегоНазначения.xml")
            .unwrap();
        assert!(
            result.classes.iter().any(
                |c| c.name == "ОбщегоНазначения" && c.bases == Some("CommonModule".to_string())
            ),
            "Должен быть класс ОбщегоНазначения с базой CommonModule"
        );
    }

    #[test]
    fn test_tabular_section_attributes() {
        // Реквизиты внутри табличной части должны попасть в variables
        let source = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
    <Document uuid="d1">
        <Properties>
            <Name>ПоступлениеТоваров</Name>
        </Properties>
        <ChildObjects>
            <TabularSection uuid="ts1">
                <Properties>
                    <Name>Товары</Name>
                </Properties>
                <ChildObjects>
                    <Attribute uuid="ta1">
                        <Properties><Name>Номенклатура</Name></Properties>
                    </Attribute>
                    <Attribute uuid="ta2">
                        <Properties><Name>Количество</Name></Properties>
                    </Attribute>
                </ChildObjects>
            </TabularSection>
        </ChildObjects>
    </Document>
</MetaDataObject>"#;
        let parser = Xml1CParser;
        let result = parser
            .parse(source, "Documents/ПоступлениеТоваров.xml")
            .unwrap();

        // Документ
        assert!(result
            .classes
            .iter()
            .any(|c| c.name == "ПоступлениеТоваров"));
        // Табличная часть
        assert!(result.classes.iter().any(|c| c.name.contains("Товары")));
        // Реквизиты табличной части
        assert!(result.variables.iter().any(|v| v.name == "Номенклатура"));
        assert!(result.variables.iter().any(|v| v.name == "Количество"));
    }

    /// P-1: в `line` должен лежать НОМЕР СТРОКИ, а не смещение в байтах.
    /// Раньше туда шёл `reader.buffer_position()`, и у реквизитов появлялись
    /// «строки» в десятки тысяч при файле в несколько сотен строк.
    #[test]
    fn test_line_numbers_are_lines_not_byte_offsets() {
        // Строки пронумерованы: 1 — объявление XML, 8 — <Attribute>, 11 — <TabularSection>.
        let source = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\">\n\
    <Catalog uuid=\"c1\">\n\
        <Properties>\n\
            <Name>Контрагенты</Name>\n\
        </Properties>\n\
        <ChildObjects>\n\
            <Attribute uuid=\"a1\">\n\
                <Properties><Name>ИНН</Name></Properties>\n\
            </Attribute>\n\
            <TabularSection uuid=\"t1\">\n\
                <Properties><Name>Контакты</Name></Properties>\n\
            </TabularSection>\n\
        </ChildObjects>\n\
    </Catalog>\n\
</MetaDataObject>";
        let parser = Xml1CParser;
        let result = parser.parse(source, "Catalogs/Контрагенты.xml").unwrap();
        let total = source.lines().count();

        let inn = result
            .variables
            .iter()
            .find(|v| v.name == "ИНН")
            .unwrap_or_else(|| panic!("реквизит ИНН не найден: {:?}", result.variables));
        assert_eq!(
            inn.line, 8,
            "ИНН объявлен на строке 8, получено {}",
            inn.line
        );

        let ts = result
            .classes
            .iter()
            .find(|c| c.name == "ТабличнаяЧасть.Контакты")
            .unwrap_or_else(|| panic!("табличная часть не найдена: {:?}", result.classes));
        assert_eq!(
            ts.line_start, 11,
            "табличная часть открыта на строке 11, получено {}",
            ts.line_start
        );

        // Ни один номер строки не должен выходить за пределы файла
        for v in &result.variables {
            assert!(
                v.line >= 1 && v.line <= total,
                "переменная {} вне файла ({} строк): строка {}",
                v.name,
                total,
                v.line
            );
        }
        for c in &result.classes {
            assert!(
                c.line_start >= 1 && c.line_start <= total && c.line_end <= total,
                "класс {} вне файла ({} строк): {}..{}",
                c.name,
                total,
                c.line_start,
                c.line_end
            );
        }
    }
}
