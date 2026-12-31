// Парсер XML-описаний управляемых форм 1С (`*/Forms/<Имя>/Form.xml`
// или `*/Forms/<Имя>/Ext/Form.xml` в зависимости от выгрузки).
//
// Назначение — извлечь обработчики событий формы. На уровне XML
// это выглядит так:
//
//   <Form>
//     <Events>
//       <Event name="ПриОткрытии">ПриОткрытии</Event>
//       <Event name="ПередЗакрытием">ПередЗакрытиемОбработчик</Event>
//     </Events>
//   </Form>
//
// `name` — имя события платформы 1С, текстовое содержимое тега —
// имя процедуры в модуле формы. Они часто совпадают, но БСП-расширения
// могут проксировать стандартные события на свои обработчики, тогда
// имена расходятся.
//
// Реальные дампы 1С могут отличаться по namespace и обёрткам; парсер
// делает мягкое сопоставление по local-имени тега, без жёсткой
// привязки к конкретной структуре XML — это позволяет обрабатывать
// и DumpConfigToFiles, и v8unpack-выгрузку, и форматы расширений.

use std::path::Path;

use anyhow::{Context, Result};
use quick_xml::events::Event;
use quick_xml::Reader;

use super::{general_ref_text, BytesTextExt};
use code_index_core::indexer::form_bin;

/// Один обработчик события формы.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormHandler {
    /// Имя события платформы 1С: `ПриОткрытии`, `ПередЗакрытием`, `ПриСозданииНаСервере`...
    pub event: String,
    /// Имя процедуры в модуле формы, на которую назначен обработчик.
    pub handler: String,
    /// Элемент формы, которому принадлежит обработчик (`СуммаДокумента`,
    /// `ТоварыКоличество`). `None` — обработчик самой формы, а не элемента.
    /// Имена элементов уникальны в пределах формы, поэтому путь вложенности
    /// не хранится: к элементу обращаются как `Элементы.<Имя>`.
    pub element: Option<String>,
    /// Вид привязки: `"event"` — событие формы или её элемента; `"command"` —
    /// команда формы (`<Command name="Кнопка"><Action>Процедура</Action>`).
    ///
    /// Платформа зовёт процедуру в обоих случаях — вызова в коде нет ни у той,
    /// ни у другой. Но команда отличается тем, что её видно в интерфейсе: это
    /// кнопка, и имя у неё своё, а не имя события. Для графа и привязок
    /// `get_callers` разницы нет, а в выдаче `get_form_handlers` — есть.
    pub kind: &'static str,
}

/// Нормализует имя события ФОРМЫ к русскому виду (как в конфигураторе).
///
/// В выгрузке — и в формате Конфигуратора, и в EDT — события формы и её
/// элементов записаны английскими идентификаторами платформы (`OnChange`,
/// `OnCreateAtServer`); проверено на пяти базах: русских имён нет ни одного.
/// Разработчик же видит в конфигураторе русские названия, и таблица подписок
/// (`event_subscriptions`) тоже хранит русские — поэтому переводим и здесь,
/// чтобы выдача была единообразной.
///
/// Словарь событий ПОДПИСОК (`event_subscriptions::event_to_russian`) для этого
/// не годится: он собран под события объектов и с событиями форм пересекается
/// всего в нескольких именах — от него получалась мешанина, где `ПередЗаписью`
/// стоит рядом с непереведённым `BeforeWriteAtServer`.
///
/// Неизвестные имена возвращаются как есть — ничего не теряется. Так же
/// проходят идентификаторы событий внешних компонент (`9cc34712-da5f-…`),
/// которым русского имени не существует.
///
/// Соответствия не выдуманы: каждое сверено по самим конфигурациям. Обработчики
/// в 1С называют по образцу «ИмяЭлемента + ИмяСобытия»
/// (`СуммаДокументаПриИзменении`), поэтому русское имя события читается из
/// хвоста имени процедуры. Проверка «сколько обработчиков события кончаются на
/// предполагаемое имя» прогнана по четырём типовым конфигурациям; она же
/// поправила два неверных перевода (`EditTextChange` — без приставки «При»,
/// `AdditionalDetailProcessing` — другой порядок слов).
pub fn form_event_to_russian(event: &str) -> &str {
    match event {
        // ── События самой формы ──────────────────────────────────────────
        "OnOpen" => "ПриОткрытии",
        "OnClose" => "ПриЗакрытии",
        "BeforeClose" => "ПередЗакрытием",
        "OnCreateAtServer" => "ПриСозданииНаСервере",
        "OnReadAtServer" => "ПриЧтенииНаСервере",
        "BeforeWrite" => "ПередЗаписью",
        "BeforeWriteAtServer" => "ПередЗаписьюНаСервере",
        "OnWriteAtServer" => "ПриЗаписиНаСервере",
        "AfterWrite" => "ПослеЗаписи",
        "AfterWriteAtServer" => "ПослеЗаписиНаСервере",
        "FillCheckProcessingAtServer" => "ОбработкаПроверкиЗаполненияНаСервере",
        "NotificationProcessing" => "ОбработкаОповещения",
        "ChoiceProcessing" => "ОбработкаВыбора",
        "NewWriteProcessing" => "ОбработкаЗаписиНового",
        "OnReopen" => "ПриПовторномОткрытии",
        "ExternalEvent" => "ВнешнееСобытие",
        "URLProcessing" => "ОбработкаНавигационнойСсылки",
        "OnSaveDataInSettingsAtServer" => "ПриСохраненииДанныхВНастройкахНаСервере",
        "OnLoadDataFromSettingsAtServer" => "ПриЗагрузкеДанныхИзНастроекНаСервере",
        "BeforeLoadDataFromSettingsAtServer" => "ПередЗагрузкойДанныхИзНастроекНаСервере",
        // ── События элементов формы ──────────────────────────────────────
        "OnChange" => "ПриИзменении",
        "StartChoice" => "НачалоВыбора",
        "StartListChoice" => "НачалоВыбораИзСписка",
        "Clearing" => "Очистка",
        "Opening" => "Открытие",
        "AutoComplete" => "АвтоПодбор",
        "TextEditEnd" => "ОкончаниеВводаТекста",
        "EditTextChange" => "ИзменениеТекстаРедактирования",
        "Click" => "Нажатие",
        "Selection" => "Выбор",
        "ValueChoice" => "ВыборЗначения",
        "BeforeAddRow" => "ПередНачаломДобавления",
        "BeforeRowChange" => "ПередНачаломИзменения",
        "BeforeDeleteRow" => "ПередУдалением",
        "AfterDeleteRow" => "ПослеУдаления",
        "OnStartEdit" => "ПриНачалеРедактирования",
        "OnEditEnd" => "ПриОкончанииРедактирования",
        "BeforeEditEnd" => "ПередОкончаниемРедактирования",
        "OnActivateRow" => "ПриАктивизацииСтроки",
        "OnActivateCell" => "ПриАктивизацииЯчейки",
        "OnActivateField" => "ПриАктивизацииПоля",
        "OnActivate" => "ПриАктивизации",
        "Drag" => "Перетаскивание",
        "DragStart" => "НачалоПеретаскивания",
        "DragEnd" => "ОкончаниеПеретаскивания",
        "DragCheck" => "ПроверкаПеретаскивания",
        "BeforeExpand" => "ПередРазворачиванием",
        "BeforeCollapse" => "ПередСворачиванием",
        "OnCurrentPageChange" => "ПриСменеСтраницы",
        "OnGetDataAtServer" => "ПриПолученииДанныхНаСервере",
        "DetailProcessing" => "ОбработкаРасшифровки",
        "AdditionalDetailProcessing" => "ОбработкаДополнительнойРасшифровки",
        "DocumentComplete" => "ДокументСформирован",
        "OnClick" => "ПриНажатии",
        "Creating" => "Создание",
        // ── Расширение формы отчёта ──────────────────────────────────────
        "OnUpdateUserSettingSetAtServer" => "ПриОбновленииСоставаПользовательскихНастроекНаСервере",
        "OnSaveUserSettingsAtServer" => "ПриСохраненииПользовательскихНастроекНаСервере",
        "OnLoadUserSettingsAtServer" => "ПриЗагрузкеПользовательскихНастроекНаСервере",
        "BeforeLoadUserSettingsAtServer" => "ПередЗагрузкойПользовательскихНастроекНаСервере",
        "OnSaveVariantAtServer" => "ПриСохраненииВариантаНаСервере",
        "OnLoadVariantAtServer" => "ПриЗагрузкеВариантаНаСервере",
        "BeforeLoadVariantAtServer" => "ПередЗагрузкойВариантаНаСервере",
        "BeforePrint" => "ПередПечатью",
        // ── Редкие события: таблица, календарь, дерево, планировщик,
        //    поле HTML-документа, система взаимодействия ────────────────────
        "Tuning" => "Регулирование",
        "RefreshRequestProcessing" => "ОбработкаЗапросаОбновления",
        "URLGetProcessing" => "ОбработкаПолученияНавигационнойСсылки",
        "URLListGetProcessing" => "ОбработкаПолученияСпискаНавигационныхСсылок",
        "NavigationProcessing" => "ОбработкаПерехода",
        "ActivationProcessing" => "ОбработкаАктивизации",
        "OnChangeAreaContent" => "ПриИзмененииСодержимогоОбласти",
        "OnPeriodOutput" => "ПриВыводеПериода",
        "OnIntervalEditEnd" => "ПриОкончанииРедактированияИнтервала",
        "OnActivateDate" => "ПриАктивизацииДаты",
        "OnCurrentParentChange" => "ПриСменеТекущегоРодителя",
        "OnCurrentRepresentationPeriodChange" => "ПриСменеТекущегоПериодаОтображения",
        "MultipleValueOpening" => "ОткрытиеМножественногоЗначения",
        "MultipleValuesDelete" => "УдалениеМножественныхЗначений",
        "BeforeStartEdit" => "ПередНачаломРедактирования",
        "BeforeStartQuickEdit" => "ПередНачаломБыстрогоРедактирования",
        "BeforeCreate" => "ПередСозданием",
        "BeforeDelete" => "ПередУдалением",
        "BeforeExecute" => "ПередВыполнением",
        "CommandGenerateProcessing" => "ОбработкаФормированияКоманд",
        "OnMainServerAvailabilityChange" => "ПриИзмененииДоступностиОсновногоСервера",
        "OnClientApplicationSuspend" => "ПриЗасыпанииКлиентскогоПриложения",
        "OnClientApplicationResume" => "ПриПробужденииКлиентскогоПриложения",
        "OnReopenFromOtherServer" => "ПриПереоткрытииСДругогоСервера",
        "BeforeReopenFromOtherServer" => "ПередПереоткрытиемСДругогоСервера",
        "AddInDetachmentOnError" => "ОтключениеВнешнейКомпонентыПриОшибке",
        "OnChangeDisplaySettings" => "ПриИзмененииПараметровЭкрана",
        "CollaborationSystemUsersAutoComplete" => "АвтоПодборПользователейСистемыВзаимодействия",
        "CollaborationSystemUsersChoiceFormGetProcessing" => {
            "ОбработкаПолученияФормыВыбораПользователейСистемыВзаимодействия"
        }
        other => other,
    }
}

/// Сериализовать обработчики для колонки `metadata_forms.handlers_json`.
/// Формат общий для обоих форматов выгрузки; `element` опускается у
/// обработчиков самой формы.
pub fn handlers_to_json(handlers: &[FormHandler]) -> Result<String> {
    Ok(serde_json::to_string(&handler_values(handlers, None))?)
}

pub(crate) fn handler_values(
    handlers: &[FormHandler],
    source_path: Option<&str>,
) -> Vec<serde_json::Value> {
    handlers
        .iter()
        .map(|h| {
            let mut obj = serde_json::Map::new();
            obj.insert("event".to_string(), serde_json::json!(h.event));
            obj.insert("handler".to_string(), serde_json::json!(h.handler));
            if let Some(el) = &h.element {
                obj.insert("element".to_string(), serde_json::json!(el));
            }
            // Пометку `kind` пишем только командам: у событий она по умолчанию,
            // и лишний ключ в каждой строке — это рост `handlers_json` на всех
            // формах конфигурации ради значения, которое и так ожидаемо.
            if h.kind == "command" {
                obj.insert("kind".to_string(), serde_json::json!("command"));
            }
            if let Some(path) = source_path {
                obj.insert("source_path".to_string(), serde_json::json!(path));
            }
            serde_json::Value::Object(obj)
        })
        .collect()
}

/// Распарсить XML-описание формы.
pub fn parse_form_xml(content: &str) -> Result<Vec<FormHandler>> {
    parse_events(content, true)
}

pub(crate) fn parse_events(content: &str, translate: bool) -> Result<Vec<FormHandler>> {
    let mut reader = Reader::from_str(content);
    // Текст вокруг XML-сущности приходит частями, поэтому обрезаем его
    // только после сборки.
    reader.config_mut().trim_text(false);

    let mut out = Vec::new();
    let mut buf = Vec::new();
    let mut current_event_name: Option<String> = None;
    // Имя команды, внутри которой мы находимся (`<Command name="Кнопка">`).
    let mut current_command_name: Option<String> = None;
    let mut tag_stack: Vec<String> = Vec::new();
    // Владельцы обработчиков: по элементу формы на каждый открытый тег с
    // атрибутом `name` (`<InputField name="Товар">`, `<Table name="Товары">`).
    // Владелец обработчика — ближайший такой предок; пусто — сама форма.
    let mut owner_stack: Vec<Option<String>> = Vec::new();
    let mut acc = String::new();

    loop {
        let position = reader.buffer_position();
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e) | Event::Empty(e)) if e.name().as_ref().starts_with(b"<") => {
                return Err(form_xml_error(content, position, "invalid XML tag name"));
            }
            Ok(Event::Start(e)) => {
                let local = local_name(e.name().as_ref());
                if local == "BaseForm" {
                    let end = e.to_end().into_owned();
                    reader
                        .read_to_end_into(end.name(), &mut Vec::new())
                        .map_err(|error| form_xml_error(content, reader.error_position(), error))?;
                    buf.clear();
                    continue;
                }
                // Атрибут `name` есть и у тега события (там это имя события),
                // и у тегов элементов формы (там это имя элемента).
                let mut name_value: Option<String> = None;
                for a in e.attributes().with_checks(false).flatten() {
                    if local_name(a.key.as_ref()) == "name" {
                        let v = a
                            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            .map(|s| s.into_owned())
                            .unwrap_or_default();
                        name_value = Some(v);
                    }
                }
                if local == "Event" {
                    current_event_name = name_value;
                    owner_stack.push(None);
                } else if local == "Command" {
                    // Команда формы: имя команды видно в интерфейсе как кнопка,
                    // а процедуру-обработчик задаёт вложенный `<Action>`.
                    current_command_name = name_value;
                    owner_stack.push(None);
                } else {
                    owner_stack.push(name_value.filter(|v| !v.is_empty()));
                }
                tag_stack.push(local);
            }
            Ok(Event::End(e)) => {
                let local = local_name(e.name().as_ref());
                if local == "Event" {
                    let handler_name = std::mem::take(&mut acc).trim().to_string();
                    if let Some(event_name) = &current_event_name {
                        if !handler_name.is_empty() && !event_name.is_empty() {
                            // Ближайший предок с именем — сам тег `Event`
                            // владельцем не считается (он уже вытолкнут в None).
                            let element = owner_stack.iter().rev().find_map(|o| o.clone());
                            out.push(FormHandler {
                                event: if translate {
                                    form_event_to_russian(event_name).to_string()
                                } else {
                                    event_name.clone()
                                },
                                handler: handler_name,
                                element,
                                kind: "event",
                            });
                        }
                    }
                } else if local == "Action" {
                    // `<Action>` внутри `<Command>`: процедура-обработчик
                    // команды формы. Платформа зовёт её так же, как событие, —
                    // вызова в коде нет, и без этой ветки такая процедура
                    // выглядела неиспользуемой.
                    let handler_name = std::mem::take(&mut acc).trim().to_string();
                    if let Some(cmd) = current_command_name.clone() {
                        if !handler_name.is_empty() && !cmd.is_empty() {
                            out.push(FormHandler {
                                event: cmd,
                                handler: handler_name,
                                element: None,
                                kind: "command",
                            });
                        }
                    }
                } else {
                    acc.clear();
                }
                if local == "Event" {
                    current_event_name = None;
                }
                if local == "Command" {
                    current_command_name = None;
                }
                tag_stack.pop();
                owner_stack.pop();
            }
            Ok(Event::Text(text)) => {
                let parent = tag_stack.last().map(|s| s.as_str()).unwrap_or("");
                if parent == "Event" || parent == "Action" {
                    let txt = text.unescape().unwrap_or_default();
                    acc.push_str(&txt);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                let parent = tag_stack.last().map(|s| s.as_str()).unwrap_or("");
                if parent == "Event" || parent == "Action" {
                    acc.push_str(&general_ref_text(&r));
                }
            }
            Ok(Event::Empty(_)) => {
                current_event_name = None;
                acc.clear();
            }
            Ok(Event::Eof) => {
                if let Some(tag) = tag_stack.last() {
                    return Err(form_xml_error(
                        content,
                        reader.buffer_position(),
                        format_args!("missing closing tag for <{tag}>"),
                    ));
                }
                break;
            }
            Err(e) => {
                return Err(form_xml_error(content, reader.error_position(), e));
            }
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

fn form_xml_error(content: &str, position: u64, error: impl std::fmt::Display) -> anyhow::Error {
    let prefix = &content.as_bytes()[..(position as usize).min(content.len())];
    let line = prefix.iter().filter(|&&byte| byte == b'\n').count() + 1;
    anyhow::anyhow!("Form XML, строка {line}: {error}")
}

#[cfg(test)]
#[test]
fn malformed_form_reports_line_and_discards_handlers() {
    let first = "<Form>\n<Event name=\"OnCreateAtServer\">Create</Event>\n<ChildItems>\n";
    let rest = "<Event name=\"OnChange\">Changed</Event></ChildItems></Form>";
    assert_eq!(parse_form_xml(&format!("{first}{rest}")).unwrap().len(), 2);
    for (xml, diagnostic) in [
        (first.to_owned(), "missing closing tag for <ChildItems>"),
        (
            format!("{first}<<<<<<< HEAD\n{rest}"),
            "invalid XML tag name",
        ),
    ] {
        let error = parse_form_xml(&xml).unwrap_err().to_string();
        assert!(error.contains("строка 4"), "{error}");
        assert!(error.contains(diagnostic), "{error}");
    }
}

/// Прочитать XML формы по пути. Возвращает пустой Vec если файла нет —
/// форма может быть закодирована в другом формате выгрузки.
pub fn parse_form_file(path: &Path) -> Result<Vec<FormHandler>> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    if form_bin::is_form_bin(path) {
        let bytes = std::fs::read(path)
            .with_context(|| format!("Не удалось прочитать {}", path.display()))?;
        let layout =
            form_bin::form_layout(&bytes).context("в Form.bin нет разметки обычной формы")?;
        return Ok(parse_ordinary_form(&layout));
    }
    let content = crate::xml::read_text(path)
        .with_context(|| format!("Не удалось прочитать {}", path.display()))?;
    parse_form_xml(&content)
}

/// Тип, под которым обычная форма хранит обработчик события.
const ORDINARY_HANDLER: &str = "e1692cc2-605b-4535-84dd-28440238746c";

/// События самой обычной формы по коду. Соответствие сверено по выгрузке, где
/// процедуры названы именами событий: у каждого кода имя одно во всех формах.
fn ordinary_form_event(code: &str) -> Option<&'static str> {
    Some(match code {
        "70000" => "ПередОткрытием",
        "70001" => "ПриОткрытии",
        "70002" => "ПередЗакрытием",
        "70003" => "ПриЗакрытии",
        "70004" => "ОбработкаВыбора",
        "70007" => "ОбработкаОповещения",
        "70009" => "ОбновлениеОтображения",
        "80000" => "ПередЗаписью",
        "80001" => "ПриЗаписи",
        "80002" => "ПослеЗаписи",
        _ => return None,
    })
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn is_name(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// `6,<идентификатор кнопки>,1` — начало записи о кнопке командной панели.
fn is_panel_button(code: &str) -> bool {
    let mut fields = code.split(',');
    let start = (fields.next(), fields.next(), fields.next(), fields.next());
    matches!(start, (Some(version), Some(id), Some(count), None)
        if is_number(version) && is_number(count) && id.len() == 36 && id.split('-').count() == 5)
}

/// Обработчики событий обычной формы из её разметки:
/// `{<код события>,<тип>,{3,"<процедура>",…`. Код события элемента зависит от вида
/// элемента, поэтому имя такого события не называется, остаётся код.
///
/// У кнопки командной панели на месте кода стоит её идентификатор:
/// `{6,<идентификатор>,1,<тип>,{3,"<процедура>",{1,"<действие>",…`. Это команда формы,
/// и называется она именем действия.
pub fn parse_ordinary_form(layout: &str) -> Vec<FormHandler> {
    let mut handlers = Vec::new();
    for (at, _) in layout.match_indices(ORDINARY_HANDLER) {
        let before = layout[..at].trim_end_matches(',');
        let Some((_, code)) = before.rsplit_once('{') else {
            continue;
        };
        let mut quoted = layout[at + ORDINARY_HANDLER.len()..].split('"');
        let name = quoted.nth(1).unwrap_or("");
        let is_button = is_panel_button(code);
        if !(is_button || is_number(code)) || !is_name(name) {
            continue;
        }
        let (event, kind) = if is_button {
            let action = quoted.nth(1).filter(|action| is_name(action));
            (action.unwrap_or(name).to_owned(), "command")
        } else {
            let event = ordinary_form_event(code)
                .map_or_else(|| format!("событие элемента, код {code}"), str::to_owned);
            (event, "event")
        };
        handlers.push(FormHandler {
            event,
            handler: name.to_owned(),
            element: None,
            kind,
        });
    }
    handlers
}

fn local_name(name: &[u8]) -> String {
    let s = String::from_utf8_lossy(name);
    match s.find(':') {
        Some(idx) => s[idx + 1..].to_string(),
        None => s.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_form_handlers_are_read_from_the_layout() {
        let one = |code: &str, name: &str| {
            format!("{{{code},{ORDINARY_HANDLER},\r\n{{3,\"{name}\",\r\n{{1,\"{name}\",\r\n{{1,1}}}}}}}}")
        };
        let layout = format!(
            "{{27,{{1,{}}},{{2,{},{}}}}},{{0,{ORDINARY_HANDLER}}}",
            one("70001", "ПриОткрытии"),
            one("47", "СписокПриВыводеСтроки"),
            one("70000", "ПроверитьПрава"),
        );
        let got: Vec<_> = parse_ordinary_form(&layout)
            .into_iter()
            .map(|h| (h.event, h.handler))
            .collect();
        assert_eq!(
            got,
            [
                ("ПриОткрытии".to_string(), "ПриОткрытии".to_string()),
                (
                    "событие элемента, код 47".to_string(),
                    "СписокПриВыводеСтроки".to_string()
                ),
                ("ПередОткрытием".to_string(), "ПроверитьПрава".to_string()),
            ]
        );
    }

    /// Кнопка командной панели: на месте кода события — идентификатор кнопки.
    #[test]
    fn panel_buttons_of_an_ordinary_form_are_commands() {
        const ID: &str = "d4472289-3ce7-43d3-a718-3c9c4c0d2a59";
        let entry = |code: &str, handler: &str, action: &str| {
            format!(
                "{{{code},{ORDINARY_HANDLER},\r\n{{3,\"{handler}\",\r\n{{1,\"{action}\",\r\n\
                 {{1,1,\r\n{{\"ru\",\"Начать запись\"}}\r\n}}}}}}}}"
            )
        };
        let layout = [
            entry(&format!("6,{ID},1"), "НачатьЗапись", "ДействиеЗаписи"),
            entry("0", "КнопкаНажатие", "КнопкаНажатие"),
            // Не кнопка: короткий идентификатор, лишнее поле, буква вместо числа.
            entry("6,d4472289,1", "Чужая", "Чужая"),
            entry(&format!("6,{ID},1,1"), "Чужая", "Чужая"),
            entry(&format!("a,{ID},1"), "Чужая", "Чужая"),
            entry("70001", "ПриОткрытии", "ПриОткрытии"),
        ]
        .join(",");
        let got: Vec<_> = parse_ordinary_form(&layout)
            .into_iter()
            .map(|h| format!("{} {}: {}", h.kind, h.event, h.handler))
            .collect();
        assert_eq!(
            got,
            [
                "command ДействиеЗаписи: НачатьЗапись",
                "event событие элемента, код 0: КнопкаНажатие",
                "event ПриОткрытии: ПриОткрытии",
            ]
        );
    }

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form>
  <Properties>
    <Title><v8:item lang="ru"><v8:content>Форма документа</v8:content></v8:item></Title>
  </Properties>
  <Events>
    <Event name="ПриОткрытии">ПриОткрытии</Event>
    <Event name="ПередЗакрытием">ПередЗакрытиемОбработчик</Event>
    <Event name="ПриСозданииНаСервере">ПриСозданииНаСервере</Event>
  </Events>
</Form>
"#;

    #[test]
    fn parses_three_handlers() {
        let handlers = parse_form_xml(SAMPLE).unwrap();
        assert_eq!(handlers.len(), 3);
    }

    /// Имя обработчика с XML-сущностью приходит несколькими событиями, но
    /// должно дать ровно один обработчик с полной строкой.
    #[test]
    fn сущность_в_имени_обработчика_сохраняется() {
        let xml = r#"<Form><Events>
          <Event name="OnOpen">Открытие &amp; Проверка</Event>
        </Events></Form>"#;
        let handlers = parse_form_xml(xml).unwrap();
        assert_eq!(handlers.len(), 1);
        assert_eq!(handlers[0].handler, "Открытие & Проверка");
    }

    #[test]
    fn handler_with_renamed_proc() {
        let handlers = parse_form_xml(SAMPLE).unwrap();
        let renamed = handlers
            .iter()
            .find(|h| h.event == "ПередЗакрытием")
            .unwrap();
        assert_eq!(renamed.handler, "ПередЗакрытиемОбработчик");
    }

    #[test]
    fn ignores_text_outside_event_tag() {
        // <v8:content>Форма документа</v8:content> внутри <Title> не
        // должно попасть в обработчики событий.
        let handlers = parse_form_xml(SAMPLE).unwrap();
        assert!(!handlers.iter().any(|h| h.handler.contains("Форма")));
    }

    #[test]
    fn returns_empty_for_missing_file() {
        let p = std::path::Path::new("/non/existent.xml");
        assert!(parse_form_file(p).unwrap().is_empty());
    }

    #[test]
    fn handler_of_form_element_keeps_owner() {
        // Раскладка как в реальной выгрузке: поле лежит внутри нескольких
        // групп оформления, обработчики формы — в корневом <Events>.
        let xml = r#"<?xml version="1.0"?>
<Form>
  <Events>
    <Event name="OnOpen">ПриОткрытии</Event>
  </Events>
  <ChildItems>
    <Page name="ГруппаТовары" id="18">
      <ChildItems>
        <InputField name="СуммаДокумента" id="1312">
          <ContextMenu name="СуммаДокументаКонтекстноеМеню" id="1313"/>
          <Events>
            <Event name="OnChange">СуммаДокументаПриИзменении</Event>
          </Events>
        </InputField>
      </ChildItems>
    </Page>
  </ChildItems>
</Form>
"#;
        let handlers = parse_form_xml(xml).unwrap();
        assert_eq!(handlers.len(), 2);
        let form_level = handlers.iter().find(|h| h.event == "ПриОткрытии").unwrap();
        assert_eq!(form_level.element, None);
        let field = handlers.iter().find(|h| h.event == "ПриИзменении").unwrap();
        // Владелец — само поле, а не страница-контейнер.
        assert_eq!(field.element.as_deref(), Some("СуммаДокумента"));
    }

    /// Команды формы: `<Command name="Кнопка"><Action>Процедура</Action>`.
    /// Платформа зовёт эту процедуру так же, как событие, — вызова в коде нет,
    /// и без разбора команд она выглядела неиспользуемой, а кнопка на форме —
    /// «мёртвой».
    #[test]
    fn parses_form_command_action() {
        let xml = r#"<?xml version="1.0"?>
<Form>
  <Commands>
    <Command name="ЗаполнитьПоШаблону" id="1">
      <Title><v8:item><v8:content>Заполнить по шаблону</v8:content></v8:item></Title>
      <Action>ЗаполнитьПоШаблонуОбработчик</Action>
      <CurrentRowUse>DontUse</CurrentRowUse>
    </Command>
    <Command name="Подтвердить" id="3">
      <Action>Подтвердить</Action>
    </Command>
  </Commands>
  <Events>
    <Event name="OnOpen">ПриОткрытии</Event>
  </Events>
</Form>"#;
        let handlers = parse_form_xml(xml).unwrap();
        assert_eq!(
            handlers.len(),
            3,
            "два обработчика команд и одно событие: {handlers:?}"
        );
        let cmd = handlers
            .iter()
            .find(|h| h.event == "ЗаполнитьПоШаблону")
            .expect("команда обязана разобраться");
        assert_eq!(cmd.kind, "command");
        assert_eq!(cmd.handler, "ЗаполнитьПоШаблонуОбработчик");
        assert_eq!(cmd.element, None);
        // Заголовок команды обработчиком не становится.
        assert!(!handlers.iter().any(|h| h.handler == "Заполнить по шаблону"));
        // Помечаем только команды: у событий ключа `kind` в JSON нет.
        let json = handlers_to_json(&handlers).unwrap();
        assert_eq!(json.matches("\"kind\"").count(), 2, "пометка у двух команд");
        assert!(json.contains("\"kind\":\"command\""));
    }

    #[test]
    fn form_events_translated_in_both_dump_formats() {
        // Имя события переводится, имя процедуры остаётся как в модуле.
        let xml = r#"<?xml version="1.0"?>
<Form>
  <Events>
    <Event name="OnCreateAtServer">ПриСозданииНаСервере</Event>
    <Event name="БезымянноеСобытие">Обработчик</Event>
  </Events>
</Form>
"#;
        let handlers = parse_form_xml(xml).unwrap();
        assert!(handlers.iter().any(|h| h.event == "ПриСозданииНаСервере"));
        // Неизвестное имя проходит без изменений — ничего не теряем.
        assert!(handlers.iter().any(|h| h.event == "БезымянноеСобытие"));
        // Идентификатор события внешней компоненты русского имени не имеет.
        assert_eq!(
            form_event_to_russian("9cc34712-da5f-4faa-a653-343d2085fbe8"),
            "9cc34712-da5f-4faa-a653-343d2085fbe8"
        );
        // Имена, сверенные по конфигурациям: приставки «При» у события
        // изменения текста нет, у дополнительной расшифровки — свой порядок
        // слов, а «Tuning» в конфигураторе называется «Регулирование».
        assert_eq!(
            form_event_to_russian("EditTextChange"),
            "ИзменениеТекстаРедактирования"
        );
        assert_eq!(
            form_event_to_russian("AdditionalDetailProcessing"),
            "ОбработкаДополнительнойРасшифровки"
        );
        assert_eq!(form_event_to_russian("Tuning"), "Регулирование");
    }

    #[test]
    fn handlers_json_omits_element_for_form_level() {
        let handlers = vec![
            FormHandler {
                event: "OnOpen".into(),
                handler: "ПриОткрытии".into(),
                element: None,
                kind: "event",
            },
            FormHandler {
                event: "OnChange".into(),
                handler: "СуммаПриИзменении".into(),
                element: Some("Сумма".into()),
                kind: "event",
            },
        ];
        let json = handlers_to_json(&handlers).unwrap();
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        assert!(parsed[0].get("element").is_none());
        assert_eq!(parsed[1]["element"], "Сумма");
    }

    #[test]
    fn empty_events_block_yields_empty_vec() {
        let xml = r#"<?xml version="1.0"?>
<Form>
  <Events />
</Form>
"#;
        assert!(parse_form_xml(xml).unwrap().is_empty());
    }
}
