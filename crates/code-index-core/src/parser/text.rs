use super::types::TextParseResult;

/// Простой текстовый парсер без AST
pub struct TextParser;

impl TextParser {
    /// Парсит текстовый файл — возвращает содержимое и количество строк
    pub fn parse(source: &str) -> TextParseResult {
        Self::parse_owned(source.to_owned())
    }

    pub(crate) fn parse_owned(content: String) -> TextParseResult {
        TextParseResult {
            lines_total: content.lines().count(),
            content,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_text_reuses_the_input_buffer() {
        let text = String::from("строка\r\n\nlast");
        let ptr = text.as_ptr();
        let parsed = TextParser::parse_owned(text);
        assert_eq!(parsed.content.as_ptr(), ptr);
        assert_eq!(parsed.lines_total, 3);
        assert_eq!(parsed.content, "строка\r\n\nlast");
    }
}
