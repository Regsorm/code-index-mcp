use super::form_bin::{form_module, is_form_bin};
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::path::Path;

/// Вычислить SHA-256 хеш содержимого байт и вернуть hex-строку
pub fn content_hash(content: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content);
    hex::encode(hasher.finalize())
}

/// Прочитать файл с диска и вычислить его SHA-256 хеш.
/// Возвращает кортеж (содержимое как строка, hex-хеш).
/// Не-UTF8 байты заменяются символом замены U+FFFD. Текст UTF-16 с меткой
/// порядка байтов декодируется (#138): иначе его байты NUL выдали бы его за
/// двоичный файл, и XML выгрузки в UTF-16 не попал бы в индекс. От `Form.bin`
/// обычной формы 1С берётся её модуль.
pub fn file_hash(path: &Path) -> Result<(String, String, bool)> {
    let bytes = std::fs::read(path)?;
    let hash = content_hash(&bytes);
    if let Some(text) = decode_utf16_with_bom(&bytes) {
        return Ok((text, hash, false));
    }
    if let Some(module) = is_form_bin(path).then(|| form_module(&bytes)).flatten() {
        return Ok((module, hash, false));
    }
    let is_binary = looks_binary(&bytes);
    // Потерянные байты заменяем — лучше частичный текст, чем ошибка
    let text = String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    Ok((text, hash, is_binary))
}

/// Текст модуля BSL с диска — тот же, что попадает в индекс.
pub fn module_text(path: &Path) -> std::io::Result<String> {
    if !is_form_bin(path) {
        return std::fs::read_to_string(path);
    }
    form_module(&std::fs::read(path)?)
        .ok_or_else(|| std::io::Error::other("в Form.bin нет текста модуля"))
}

/// Есть ли в тексте символ замены U+FFFD: файл не в UTF-8 и часть его байтов
/// потеряна (#211). Настоящий такой символ в исходнике — редкость, и ошибка в эту
/// сторону стоит лишней пометки.
pub fn is_lossy(text: &str) -> bool {
    text.contains('\u{FFFD}')
}

/// Текст UTF-16LE или UTF-16BE с меткой порядка байтов, без метки. `None` —
/// метки нет, длина нечётная или в тексте непарный суррогат: такие файлы
/// разбираются прежним путём.
fn decode_utf16_with_bom(bytes: &[u8]) -> Option<String> {
    let (body, big_endian) = match bytes {
        [0xFF, 0xFE, body @ ..] => (body, false),
        [0xFE, 0xFF, body @ ..] => (body, true),
        _ => return None,
    };
    let (pairs, rest) = body.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    let units: Vec<u16> = pairs
        .iter()
        .map(|&pair| {
            if big_endian {
                u16::from_be_bytes(pair)
            } else {
                u16::from_le_bytes(pair)
            }
        })
        .collect();
    String::from_utf16(&units).ok()
}

/// Двоичный ли контент. Маркеры: сигнатура контейнера 1С `FF FF FF 7F`
/// (защищённые модули поставщика — EDT выгружает их как `.bsl` с двоичным
/// образом вместо текста, конфигуратор для них использует `.bin`) либо
/// NUL-байт в первых килобайтах (классический признак не-текста). Такой
/// контент нельзя отдавать в tree-sitter: на бесструктурном вводе парсер
/// деградирует квадратично и вешает индексацию (один файл 1.3 МБ — десятки
/// минут на одном ядре). Проверено на ~81k .bsl (5 конфигураций, 2 формата
/// выгрузки): 0 ложных срабатываний — реальные исходники только UTF-8,
/// NUL не содержат.
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xFF, 0xFF, 0x7F]) || bytes.iter().take(8192).any(|&b| b == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_hash_keeps_raw_digest_and_lossy_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        for bytes in [
            &b""[..],
            "\u{feff}Процедура".as_bytes(),
            b"valid\x00tail",
            b"broken\x80\xe2\x82",
            b"\xff\xff\xff\x7f",
        ] {
            std::fs::write(&path, bytes).unwrap();
            let (text, digest, binary) = file_hash(&path).unwrap();
            assert_eq!(text, String::from_utf8_lossy(bytes));
            assert_eq!(digest, content_hash(bytes));
            assert_eq!(binary, looks_binary(bytes));
        }
    }

    #[test]
    fn file_hash_decodes_utf16_with_bom() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Catalog.xml");
        let text = "<?xml version=\"1.0\" encoding=\"UTF-16\"?><Name>Склады</Name>";
        for le in [true, false] {
            let mut bytes = if le {
                vec![0xFF, 0xFE]
            } else {
                vec![0xFE, 0xFF]
            };
            for unit in text.encode_utf16() {
                bytes.extend(if le {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                });
            }
            std::fs::write(&path, &bytes).unwrap();
            let (decoded, digest, binary) = file_hash(&path).unwrap();
            assert_eq!(decoded, text);
            assert_eq!(digest, content_hash(&bytes), "сумма — по байтам файла");
            assert!(!binary);
            // Оборванная пара байтов — прежний путь: файл двоичный.
            bytes.push(0x20);
            std::fs::write(&path, &bytes).unwrap();
            assert!(file_hash(&path).unwrap().2);
        }
    }

    #[test]
    fn test_content_hash_deterministic() {
        let h1 = content_hash(b"hello world");
        let h2 = content_hash(b"hello world");
        assert_eq!(h1, h2, "хеш должен быть детерминированным");
    }

    #[test]
    fn test_content_hash_differs() {
        let h1 = content_hash(b"hello world");
        let h2 = content_hash(b"different content");
        assert_ne!(h1, h2, "разные данные — разные хеши");
    }

    #[test]
    fn test_content_hash_known_value() {
        // SHA-256("") = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
        let empty_hash = content_hash(b"");
        assert_eq!(
            empty_hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn test_looks_binary() {
        // Сигнатура контейнера 1С (защищённый модуль, EDT кладёт его в .bsl)
        assert!(looks_binary(&[0xFF, 0xFF, 0xFF, 0x7F, 0x00, 0x02]));
        // NUL-байт в первых килобайтах — признак не-текста
        assert!(looks_binary(b"prefix\0suffix"));
        // Чистый BSL-исходник (UTF-8) — не двоичный
        assert!(!looks_binary(
            "Процедура Тест() Экспорт\nКонецПроцедуры".as_bytes()
        ));
        // Пустой файл — не двоичный
        assert!(!looks_binary(b""));
    }
}
