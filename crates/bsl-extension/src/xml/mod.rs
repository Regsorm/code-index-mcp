// Парсеры XML-выгрузок 1С, специфичные для bsl-extension.
//
// Эти парсеры дополняют generic `Xml1CParser` из core (который видит XML
// как набор «классов»). Здесь — структурированное извлечение метаданных,
// предназначенное для записи в специфичные таблицы:
//
// - `configuration` — Configuration.xml: список всех объектов конфигурации
//   (Catalog/Document/InformationRegister/...) с их именами, синонимами
//   и UUID. Источник для таблицы `metadata_objects`.
// - `forms` — *.xml в Forms/: имена обработчиков событий формы. Источник
//   для `metadata_forms`.
// - `event_subscriptions` — *.xml в EventSubscriptions/: связь
//   «событие → модуль.процедура». Источник для `event_subscriptions`.
// - `object_attributes` — XML отдельных объектов (Catalogs/<X>.xml и т.д.):
//   ссылочные типы реквизитов/измерений и свойства-ссылки шапки
//   (`<MainDataCompositionSchema>`) → рёбра графа связей данных.
//   Источник для `data_links`.
// - `metadata_refs` — связи КОНФИГУРАЦИОННОГО уровня (состав подсистем и
//   планов обмена, типы определяемых типов, расположение функциональных
//   опций) → доп. рёбра `data_links`; плюс права ролей (Rights.xml) для
//   отдельной таблицы `role_rights`.
// - `dcs` — макеты «Схема компоновки данных» (`Templates/<Имя>/Ext/Template.xml`
//   и `Template.dcs` выгрузки EDT): наборы данных с полями, связи наборов,
//   вычисляемые поля, итоги, параметры и варианты настроек. Источник для
//   таблиц `dcs_schemas` / `dcs_datasets` и рёбер `data_links` вида `dcs_query`.

use std::borrow::Cow;

use quick_xml::events::{BytesText, Event};
use quick_xml::Reader;

pub(crate) use code_index_core::parser::xml_1c::general_ref_text;

/// Совместимый с прежним quick-xml путь: декодировать XML-текст и раскрыть
/// стандартные entity (`&amp;`, `&lt;` и т.д.).
pub(crate) trait BytesTextExt {
    fn unescape(&self) -> Result<Cow<'_, str>, ()>;
}

impl BytesTextExt for BytesText<'_> {
    fn unescape(&self) -> Result<Cow<'_, str>, ()> {
        let decoded = self.xml10_content().map_err(|_| ())?;
        let unescaped = quick_xml::escape::unescape(&decoded).map_err(|_| ())?;
        match unescaped {
            Cow::Borrowed(_) => Ok(decoded),
            Cow::Owned(text) => Ok(Cow::Owned(text)),
        }
    }
}

/// Прочитать текстовый файл выгрузки (XML, `.mdo`, `.rights`, `.dcs`) с
/// распознаванием кодировки по метке порядка байтов (#138): UTF-8 с меткой и
/// без, UTF-16LE и UTF-16BE с меткой. Метка в текст не попадает. Файл в
/// неизвестной кодировке или с оборванной парой байтов UTF-16 — ошибка
/// `InvalidData`, как у `std::fs::read_to_string`, а не пустой результат.
/// Путь в текст ошибки не входит: он уходит в признак неполного разбора, где
/// абсолютный путь машины не нужен; вызывающий добавляет путь сам.
pub fn read_text(path: impl AsRef<std::path::Path>) -> std::io::Result<String> {
    decode_text(std::fs::read(path)?)
        .map_err(|reason| std::io::Error::new(std::io::ErrorKind::InvalidData, reason))
}

/// Декодировать содержимое текстового файла выгрузки, см. [`read_text`].
pub fn decode_text(bytes: Vec<u8>) -> Result<String, String> {
    fn utf16(body: &[u8], unit: fn([u8; 2]) -> u16, name: &str) -> Result<String, String> {
        let (pairs, rest) = body.as_chunks::<2>();
        if !rest.is_empty() {
            return Err(format!("{name}: нечётное число байтов, файл оборван"));
        }
        let units: Vec<u16> = pairs.iter().copied().map(unit).collect();
        String::from_utf16(&units).map_err(|e| format!("{name}: {e}"))
    }
    match bytes.as_slice() {
        [0xEF, 0xBB, 0xBF, rest @ ..] => {
            String::from_utf8(rest.to_vec()).map_err(|e| format!("UTF-8: {e}"))
        }
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes, "UTF-16LE"),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes, "UTF-16BE"),
        _ => String::from_utf8(bytes).map_err(|e| format!("не UTF-8 и нет метки UTF-16: {e}")),
    }
}

/// Повреждён ли файл выгрузки: не читается, пуст, оборван или с ошибкой разметки.
/// `None` — файл цел или его нет.
pub(crate) fn file_damage(path: &std::path::Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    match read_text(path) {
        Ok(content) => markup_damage(&content),
        Err(e) => Some(format!("файл не прочитан: {e}")),
    }
}

fn markup_damage(content: &str) -> Option<String> {
    let mut reader = Reader::from_str(content);
    let (mut depth, mut empty) = (0usize, true);
    loop {
        match reader.read_event() {
            Ok(Event::Start(_)) => {
                depth += 1;
                empty = false;
            }
            Ok(Event::End(_)) => depth = depth.saturating_sub(1),
            Ok(Event::Empty(_)) => empty = false,
            Ok(Event::Eof) if depth > 0 => {
                return Some(format!("файл оборван: не закрыто элементов — {depth}"));
            }
            Ok(Event::Eof) => return empty.then(|| "файл пуст".to_owned()),
            Ok(_) => {}
            Err(e) => {
                let at = reader.buffer_position();
                return Some(format!("ошибка разметки на позиции {at}: {e}"));
            }
        }
    }
}

/// Имя свойства метаданных, значение которого — ссылка на другой объект:
/// основная схема компоновки данных отчёта (`<MainDataCompositionSchema>` в
/// формате Конфигуратора, `<mainDataCompositionSchema>` в EDT). Идёт в
/// `data_links` ребром `link_kind = "metadata_property"`: `from_object` —
/// владелец свойства, `from_path` — это имя, `to_object` — цель ссылки.
pub(crate) const PROPERTY_REF_MAIN_DCS: &str = "MainDataCompositionSchema";

#[cfg(test)]
mod text_tests {
    use super::*;

    #[test]
    fn decode_text_recognises_bom() {
        let text = "<?xml version=\"1.0\"?><a>Товары ё</a>";
        let utf16 = |le: bool| {
            let mut out = if le {
                vec![0xFF, 0xFE]
            } else {
                vec![0xFE, 0xFF]
            };
            for unit in text.encode_utf16() {
                out.extend(if le {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                });
            }
            out
        };
        assert_eq!(decode_text(text.as_bytes().to_vec()).unwrap(), text);
        let mut bom8 = vec![0xEF, 0xBB, 0xBF];
        bom8.extend(text.as_bytes());
        assert_eq!(decode_text(bom8).unwrap(), text);
        assert_eq!(decode_text(utf16(true)).unwrap(), text);
        assert_eq!(decode_text(utf16(false)).unwrap(), text);
        // Оборванная пара байтов и чужая кодировка — ошибка, а не пустой текст.
        let mut cut = utf16(true);
        cut.pop();
        assert!(decode_text(cut).is_err());
        assert!(decode_text(vec![0xC0, 0x80]).is_err());
    }

    #[test]
    fn unescape_borrows_plain_text_and_preserves_decoding() {
        let plain = BytesText::from_escaped("Пример");
        assert!(matches!(plain.unescape(), Ok(Cow::Borrowed("Пример"))));
        let escaped = BytesText::from_escaped("A&amp;B");
        assert_eq!(escaped.unescape().unwrap(), "A&B");
        let normalized = BytesText::from_escaped("A\r\nB");
        assert_eq!(normalized.unescape().unwrap(), "A\nB");
        assert!(BytesText::from_escaped("&unknown;").unescape().is_err());
    }
}

/// Значение свойства метаданных, чья форма — готовая ссылка на объект
/// (`<MainDataCompositionSchema>Report.X.Template.ОсновнаяСхемаКомпоновкиДанных</MainDataCompositionSchema>`,
/// `<VariantsStorage>SettingsStorage.Y</VariantsStorage>`). Возвращает
/// каноническое имя, если строка на ссылку похожа: без пробелов, первый сегмент
/// — известный тип метаданных ([`configuration::KNOWN_META_TYPES`]), сегменты
/// непустые.
///
/// Ссылкой НЕ считаются: пустое значение (`<MainDataCompositionSchema/>` —
/// основная схема не задана), идентификатор выгрузки расширения вместо имени,
/// скаляр (`true`, `SpreadsheetDocument`) и любое значение со `*` (обобщённый
/// тип — из XML свойств не приходит).
pub(crate) fn metadata_reference(value: &str) -> Option<&str> {
    let v = value.trim();
    if v.len() < 3 || v.chars().any(char::is_whitespace) || v.starts_with('*') {
        return None;
    }
    let (head, rest) = v.split_once('.')?;
    if !configuration::KNOWN_META_TYPES.contains(&head) {
        return None;
    }
    if rest.split('.').any(|seg| seg.is_empty()) {
        return None;
    }
    Some(v)
}

pub mod config_dump_info;
pub mod configuration;
pub mod dcs;
// `edt_mdo` — формат 1C:EDT (`.mdo`): структура объектов, связи данных,
// синоним/шапка. Заполняет те же таблицы, что и формат Конфигуратора.
pub mod edt_mdo;
pub mod event_subscriptions;
pub mod forms;
pub mod metadata_refs;
pub mod object_attributes;
pub mod object_uuid;
