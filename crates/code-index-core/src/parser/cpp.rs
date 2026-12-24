use anyhow::Result;

use super::types::ParseResult;
use super::LanguageParser;

/// Парсер C++-файлов. Использует общий обход из `c.rs` с флагом `is_cpp = true`
/// (грамматика tree-sitter-cpp — надмножество C: те же function_definition/
/// call_expression/preproc_include плюс class_specifier с телом-методами и namespace).
pub struct CppParser;

impl Default for CppParser {
    fn default() -> Self {
        Self::new()
    }
}

impl CppParser {
    pub fn new() -> Self {
        CppParser
    }
}

impl LanguageParser for CppParser {
    fn language_name(&self) -> &str {
        "cpp"
    }

    fn file_extensions(&self) -> &[&str] {
        // `.h` тоже заявляем: в C++-репо заголовки почти всегда C++-ные.
        // Кто победит на `.h` — определяется порядком регистрации в ParserRegistry.
        &["cpp", "cxx", "cc", "hpp", "hxx", "hh", "h"]
    }

    fn parse(&self, source: &str, _file_path: &str) -> Result<ParseResult> {
        super::c::parse_c(source, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::LanguageParser;

    #[test]
    fn test_parse_cpp_class_method() {
        let parser = CppParser::new();
        let source = r#"
class Widget {
public:
    int compute(int x) {
        return helper(x);
    }
};
"#;
        let result = parser.parse(source, "test.cpp").unwrap();
        assert!(result.classes.iter().any(|c| c.name == "Widget"));
        assert!(result.functions.iter().any(|f| f.name == "compute"));
        assert!(result.calls.iter().any(|c| c.callee == "helper"));
    }

    #[test]
    fn test_parse_cpp_free_function() {
        let parser = CppParser::new();
        let source = r#"
namespace app {
    void start() {
        init();
    }
}
"#;
        let result = parser.parse(source, "test.cpp").unwrap();
        assert!(result.functions.iter().any(|f| f.name == "start"));
        assert!(result.calls.iter().any(|c| c.callee == "init"));
    }

    /// Вызовы с пространством имён и с параметрами шаблона дают одно ребро с
    /// голым именем, а приведения типов вызовами не считаются.
    #[test]
    fn test_parse_cpp_qualified_and_template_calls() {
        let parser = CppParser::new();
        let source = r#"
void m() {
    ns::inNs();
    a::b::inDeep();
    ::inGlobal();
    inTpl<int>(1);
    ns::inNsTpl<int>(1);
    p->inMember<int>(2);
    plain();
    static_cast<int>(inCast());
    dynamic_cast<A*>(p);
    const_cast<A*>(p);
    reinterpret_cast<A*>(p);
}
"#;
        let result = parser.parse(source, "test.cpp").unwrap();
        let names: Vec<&str> = result.calls.iter().map(|c| c.callee.as_str()).collect();
        assert_eq!(
            names,
            ["inNs", "inDeep", "inGlobal", "inTpl", "inNsTpl", "inMember", "plain", "inCast"]
        );
        assert!(result.calls.iter().all(|c| c.caller == "m"));
    }

    /// Операции записываются под своим именем, а не под именем параметра.
    #[test]
    fn test_parse_cpp_operators() {
        let parser = CppParser::new();
        let source = r#"
struct T {
    operator bool() { return true; }
    operator const char*() const { return text; }
    T& operator=(const T& other) { return *this; }
    int operator()(int x) { return x; }
};
T operator+(T a, T b) { return a; }
T T::operator-(T b) { return b; }
void T::method(int c) { }
template <class T> Vec<T>& Vec<T>::operator=(const Vec<T>& other) { return *this; }
template <class T> void Vec<T>::push(T value) { }
"#;
        let result = parser.parse(source, "test.cpp").unwrap();
        let names: Vec<&str> = result.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "operator bool",
                "operator const char*",
                "operator=",
                "operator()",
                "operator+",
                "operator-",
                "method",
                "operator=",
                "push",
            ]
        );
        assert_eq!(
            result.functions[0].qualified_name.as_deref(),
            Some("T::operator bool")
        );
        assert_eq!(result.functions[4].args.as_deref(), Some("(T a, T b)"));
    }
}
