//! Модуль обычной формы 1С. Конфигуратор выгружает такую форму не текстом, а
//! контейнером `<Форма>/Ext/Form.bin`: в нём документы `form` (разметка) и `module`
//! (код формы, текст UTF-8 без сжатия). Файл индексируется как модуль BSL, номера
//! строк считаются от начала документа `module`.

use std::path::Path;

const SIGNATURE: [u8; 4] = [0xFF, 0xFF, 0xFF, 0x7F];
/// Заголовок контейнера и заголовок блока: `\r\n<размер> <блок> <следующий> \r\n`.
const CONTAINER_HEADER: usize = 16;
const BLOCK_HEADER: usize = 31;
/// «Адреса нет»: конец цепочки блоков.
const NONE: usize = 0x7FFF_FFFF;

/// Содержимое обычной формы: `.../Forms/<Имя>/Ext/Form.bin` или
/// `CommonForms/<Имя>/Ext/Form.bin`.
pub fn is_form_bin(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "Form.bin")
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|dir| dir == "Ext")
}

/// Файл с кодом BSL: модуль `.bsl` или содержимое обычной формы.
pub fn is_bsl_module(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bsl"))
        || is_form_bin(path)
}

/// Расширение, по которому выбирается разбор файла: у обычной формы это `bsl`.
pub fn parser_extension(path: &Path) -> String {
    if is_form_bin(path) {
        return "bsl".to_string();
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_lowercase()
}

/// Текст модуля обычной формы. `None` — это не контейнер, он повреждён либо модуль
/// закрыт: тогда файл остаётся двоичным.
pub fn form_module(bytes: &[u8]) -> Option<String> {
    text_document(bytes, "module")
}

/// Разметка обычной формы: элементы, их свойства и обработчики событий.
pub fn form_layout(bytes: &[u8]) -> Option<String> {
    text_document(bytes, "form")
}

fn text_document(bytes: &[u8], wanted: &str) -> Option<String> {
    if !bytes.starts_with(&SIGNATURE) {
        return None;
    }
    let contents = document(bytes, CONTAINER_HEADER)?;
    let (entries, _) = contents.as_chunks::<12>();
    entries.iter().find_map(|entry| {
        let address = |at: usize| -> Option<usize> {
            Some(u32::from_le_bytes(entry.get(at..at + 4)?.try_into().ok()?) as usize)
        };
        let (header, data) = (address(0)?, address(4)?);
        // Имя документа в UTF-16LE идёт за двумя датами и служебным словом.
        let header = document(bytes, header)?;
        let (name, _) = header.get(20..)?.as_chunks::<2>();
        let name: Vec<u16> = name
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .take_while(|&unit| unit != 0)
            .collect();
        if String::from_utf16_lossy(&name) != wanted {
            return None;
        }
        String::from_utf8(document(bytes, data)?)
            .ok()
            .filter(|text| !text.contains('\0'))
    })
}

/// Документ, начатый блоком по адресу `address`: блоки связаны в цепочку, полный
/// размер записан в первом.
fn document(bytes: &[u8], mut address: usize) -> Option<Vec<u8>> {
    let mut size = None;
    let mut out = Vec::new();
    loop {
        let header = bytes.get(address..address.checked_add(BLOCK_HEADER)?)?;
        if !header.starts_with(b"\r\n") || !header.ends_with(b" \r\n") {
            return None;
        }
        let field = |at: usize| -> Option<usize> {
            usize::from_str_radix(std::str::from_utf8(header.get(at..at + 8)?).ok()?, 16).ok()
        };
        let (block, next) = (field(11)?, field(20)?);
        let size = *size.get_or_insert(field(2)?);
        // Размер из повреждённого файла не должен резервировать память.
        if size > bytes.len() {
            return None;
        }
        let start = address + BLOCK_HEADER;
        let take = block.min(size - out.len());
        out.extend_from_slice(bytes.get(start..start.checked_add(take)?)?);
        if out.len() == size {
            return Some(out);
        }
        // Пустой блок или шаг без данных зациклили бы разбор.
        if next == NONE || take == 0 {
            return None;
        }
        address = next;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn block(size: usize, data: &[u8], block: usize, next: usize) -> Vec<u8> {
        let mut out = format!("\r\n{size:08x} {block:08x} {next:08x} \r\n").into_bytes();
        out.extend_from_slice(data);
        out.resize(BLOCK_HEADER + block, 0);
        out
    }

    /// Контейнер той же раскладки, что у Конфигуратора: оглавление, затем заголовок и
    /// данные каждого документа. Данные `module` разбиты на два блока.
    pub(crate) fn container(documents: &[(&str, &str)]) -> Vec<u8> {
        let mut bytes = vec![0; CONTAINER_HEADER];
        bytes[..4].copy_from_slice(&SIGNATURE);
        bytes[4..8].copy_from_slice(&512u32.to_le_bytes());
        let contents_at = bytes.len();
        bytes.extend(block(12 * documents.len(), &[], 512, NONE));
        let mut contents = Vec::new();
        for (name, text) in documents {
            let mut header = vec![0; 20];
            header.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
            header.extend([0; 4]);
            contents.extend((bytes.len() as u32).to_le_bytes());
            bytes.extend(block(header.len(), &header, header.len(), NONE));
            contents.extend((bytes.len() as u32).to_le_bytes());
            contents.extend((NONE as u32).to_le_bytes());
            let (first, second) = text.as_bytes().split_at(text.len() / 2);
            let next = bytes.len() + BLOCK_HEADER + first.len();
            if first.is_empty() {
                bytes.extend(block(text.len(), text.as_bytes(), text.len().max(8), NONE));
            } else {
                bytes.extend(block(text.len(), first, first.len(), next));
                bytes.extend(block(0, second, second.len(), NONE));
            }
        }
        let at = contents_at + BLOCK_HEADER;
        bytes[at..at + contents.len()].copy_from_slice(&contents);
        bytes
    }

    #[test]
    fn module_is_read_from_the_container() {
        let code = "\u{feff}Процедура ПриОткрытии()\r\n\tОбновить();\r\nКонецПроцедуры\r\n";
        let bytes = container(&[("form", "{27,{18}}"), ("module", code)]);
        assert_eq!(form_module(&bytes).as_deref(), Some(code));
        // Форма без кода — пустой модуль, а не двоичный файл.
        assert_eq!(
            form_module(&container(&[("form", "{27}"), ("module", "")])).as_deref(),
            Some("")
        );
    }

    #[test]
    fn broken_or_foreign_container_is_refused() {
        assert_eq!(form_module(b"plain text"), None);
        assert_eq!(form_module(&container(&[("form", "{27,{18}}")])), None);
        let bytes = container(&[("form", "{27,{18}}"), ("module", "Процедура А()")]);
        for cut in 0..bytes.len() {
            assert_eq!(form_module(&bytes[..cut]), None, "обрыв на {cut}");
        }
        // Цепочка, указывающая сама на себя, не зацикливает разбор.
        let mut looped = bytes.clone();
        let at = CONTAINER_HEADER;
        looped[at + 2..at + 10].copy_from_slice(b"00000220");
        looped[at + 20..at + 28].copy_from_slice(b"00000010");
        let _ = form_module(&looped);
    }

    #[test]
    fn only_the_form_content_file_is_recognised() {
        for path in [
            "Catalogs/Т/Forms/Ф/Ext/Form.bin",
            "CommonForms/Ф/Ext/Form.bin",
        ] {
            assert!(is_form_bin(Path::new(path)), "{path}");
        }
        for path in [
            "Catalogs/Т/Ext/ObjectModule.bin",
            "Form.bin",
            "CommonTemplates/М/Ext/Template.bin",
        ] {
            assert!(!is_form_bin(Path::new(path)), "{path}");
        }
    }
}
