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

    /// Ветка `else if` после `#else` функцией не считается, а вызовы в ней — вызовы
    /// окружающей функции. `short()` — приведение типа (#194).
    #[test]
    fn test_parse_cpp_reserved_words_are_not_functions() {
        let parser = CppParser::new();
        let source = r#"
void m(int a, int b) {
  if (a) { g(); }
#ifdef Q
  else if (a) { g(); }
#else
  else if (b) { h(); }
#endif
  int c = short() + unsigned();
}
"#;
        let result = parser.parse(source, "a.cpp").unwrap();
        let names: Vec<&str> = result.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["m"]);
        let mut calls: Vec<(&str, &str)> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        calls.sort();
        assert_eq!(calls, [("m", "g"), ("m", "g"), ("m", "h")]);
    }

    /// Макросы вокруг объявлений не прячут класс и не становятся именем функции.
    #[test]
    fn test_parse_cpp_macros_around_declarations() {
        let source = r#"
#include <vector>
FMT_BEGIN_NAMESPACE
class EXPORT Buffer { void grow() { inGrow(); } };
struct MY_API Row final : public Base { void read() const LOCKS_EXCLUDED(mu_) { inRead(); } };
class URL final : public Base { int size() NOEXCEPT { return 1; } };
void work(int a) EXCLUSIVE(mu_,
                           other_) noexcept { inWork(); }
FMT_END_NAMESPACE  // конец
"#;
        let result = CppParser::new().parse(source, "a.cpp").unwrap();
        let classes: Vec<_> = result
            .classes
            .iter()
            .map(|c| (c.name.as_str(), c.bases.as_deref(), c.line_start))
            .collect();
        assert_eq!(
            classes,
            [
                ("Buffer", None, 4),
                ("Row", Some("Base"), 5),
                ("URL", Some("Base"), 6),
            ]
        );
        let functions: Vec<_> = result
            .functions
            .iter()
            .map(|f| (f.name.as_str(), f.return_type.as_deref(), f.line_end))
            .collect();
        assert_eq!(
            functions,
            [
                ("grow", Some("void"), 4),
                ("read", Some("void"), 5),
                ("size", Some("int"), 6),
                ("work", Some("void"), 8),
            ]
        );
        let calls: Vec<_> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        assert_eq!(
            calls,
            [("grow", "inGrow"), ("read", "inRead"), ("work", "inWork")]
        );
        // Текст в индексе — исходный, вместе с макросом.
        assert!(result.functions[1].body.contains("LOCKS_EXCLUDED(mu_)"));
    }

    /// Макросы на своей строке перед классом, перед `public:` и перед конструктором
    /// не прячут ни класс, ни его конструкторы (glog).
    #[test]
    fn test_parse_cpp_macro_lines_inside_a_class() {
        let source = r#"
class API_EXPORT Message {
 public:
  DISABLE_WARNING(4275)
  class API_EXPORT Stream : public std::ostream {
    WARNING_POP()
   public:
    ATTR_USED
    Stream(char* buf, int len) : std::ostream(nullptr), buf_(buf, len) { rdbuf(&buf_); }
    Stream(Stream&& other) noexcept : std::ostream(nullptr) { swap(other); }
    int ctr() const { return ctr_; }
    using value_type = int;
  };
  template <class K = int, If<Bound<K, true>> = 0>
  Iter put(K&& key CAPTURED_BY_THIS, int n) LIFETIME_BOUND { return place(key); }
  void flush() { send(); }
};
"#;
        let result = CppParser::new().parse(source, "a.cpp").unwrap();
        let classes: Vec<_> = result.classes.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(classes, ["Message", "Stream", "value_type"]);
        let functions: Vec<_> = result
            .functions
            .iter()
            .map(|f| (f.name.as_str(), f.line_start))
            .collect();
        assert_eq!(
            functions,
            [
                ("Stream", 9),
                ("Stream", 10),
                ("ctr", 11),
                ("put", 15),
                ("flush", 16)
            ]
        );
        let placed =
            |c: &crate::parser::types::ParsedCall| c.caller == "put" && c.callee == "place";
        assert!(result.calls.iter().any(placed));
    }

    /// Несколько макросов у класса, макрос перед `template` и перед конструктором на той
    /// же строке (abseil, fmt).
    #[test]
    fn test_parse_cpp_macros_before_declarations() {
        let source = r#"
class NULLABLE ATTR_OWNER Callable : private Base { using Impl = Base; void call() { run(); } };
class API URL final { int port() { return 1; } };
API_EXPORT
template <typename T> struct is_adaptor { static auto check(T* p) -> int { return probe(p); } };
class View {
 public:
  LIB_CONSTEXPR View(const char* s) : data_(s) { size_ = length(s); }
  LIB_INLINE explicit View(int n) { fill(n); }
};
"#;
        let result = CppParser::new().parse(source, "a.cpp").unwrap();
        let classes: Vec<_> = result
            .classes
            .iter()
            .map(|c| (c.name.as_str(), c.line_start))
            .collect();
        assert_eq!(
            classes,
            [
                ("Callable", 2),
                ("Impl", 2),
                ("URL", 3),
                ("is_adaptor", 5),
                ("View", 6)
            ]
        );
        let functions: Vec<_> = result
            .functions
            .iter()
            .map(|f| f.qualified_name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(
            functions,
            [
                "Callable::call",
                "URL::port",
                "is_adaptor::check",
                "View::View",
                "View::View"
            ]
        );
    }

    /// `namespace` и `requires`, которые рядом с ошибкой разбора выглядят функциями,
    /// в индекс не попадают, а их содержимое остаётся на месте (fmt, abseil).
    #[test]
    fn test_parse_cpp_namespace_and_requires_are_not_functions() {
        let source = r#"
namespace lib {
PRAGMA_CLANG(diagnostic error "-Wreturn")

API_EXPORT
enum class format { disabled, map };

namespace detail {
using size_type = int;
void work() { step(); }
}
}
class Set {
 public:
  template <int N = 0>
  Iter insert(Value v)
      LIFETIME_BOUND
#if CPLUSPLUS >= 202002L
    requires(!Bound<V>::value)
#endif
  {
    return emplace(v);
  }
  int size() { return count(); }
};
"#;
        let result = CppParser::new().parse(source, "a.cpp").unwrap();
        let functions: Vec<_> = result.functions.iter().map(|f| f.name.as_str()).collect();
        for name in ["detail", "requires", "namespace"] {
            assert!(!functions.contains(&name), "{functions:?}");
        }
        for name in ["work", "insert", "size"] {
            assert!(functions.contains(&name), "{name}: {functions:?}");
        }
        let classes: Vec<_> = result.classes.iter().map(|c| c.name.as_str()).collect();
        assert!(classes.contains(&"size_type") && classes.contains(&"Set"));
        let calls: Vec<_> = result.calls.iter().map(|c| c.callee.as_str()).collect();
        for name in ["step", "emplace", "count"] {
            assert!(calls.contains(&name), "{name}: {calls:?}");
        }
    }

    /// Имя прописными буквами само по себе не макрос.
    #[test]
    fn test_parse_cpp_upper_case_names_are_kept() {
        let source = r#"
class FOO { };
struct POINT { int x; };
struct POINT origin { };
struct __attribute__((packed)) HEADER { int x; };
class alignas(8) CELL { explicit(true) CELL(int a) { fill(a); } };
void loop(int a) {
    if (a) FOR_EACH(i, a) { step(i); }
    while (a &&
        LAST_END
        && ready(a)) { CHECK(a); }
    use(new (a) ROW { make() });
}
"#;
        let result = CppParser::new().parse(source, "a.cpp").unwrap();
        let named = |name: &str| result.classes.iter().any(|c| c.name == name);
        assert!(named("FOO") && named("POINT") && !named("origin"));
        assert!(named("HEADER") && named("CELL"));
        assert!(result.functions.iter().any(|f| f.name == "CELL"));
        let calls: Vec<_> = result.calls.iter().map(|c| c.callee.as_str()).collect();
        assert_eq!(
            calls,
            ["fill", "FOR_EACH", "step", "ready", "CHECK", "use", "make"]
        );
    }

    /// Скобки в `#if` и в комментарии к макросу строкой ниже не относятся.
    #[test]
    fn test_parse_cpp_macro_below_other_brackets() {
        let source = r#"
#if !defined(NO_THROW)
TEST_CASE("one") { inOne(); }
#endif
// как в g(x)
TEST_CASE("two") { inTwo(); }
"#;
        let result = CppParser::new().parse(source, "a.cpp").unwrap();
        let calls: Vec<_> = result.calls.iter().map(|c| c.callee.as_str()).collect();
        assert_eq!(calls, ["TEST_CASE", "inOne", "TEST_CASE", "inTwo"]);
    }

    /// Код глубже предела обхода отмечен как разобранный не полностью (#194).
    #[test]
    fn too_deep_file_is_marked_incomplete() {
        let parser = CppParser::new();
        let deep = format!("void deep() {{ out << f(){}; }}\n", " << 1".repeat(520));
        let result = parser.parse_guarded(&deep, "a.cpp").unwrap();
        let reason = result.incomplete.map(|issue| issue.reason);
        assert_eq!(
            reason.as_deref(),
            Some(crate::parser::types::PARSE_TOO_DEEP)
        );
        let flat = parser.parse_guarded("void m() { f(); }", "a.cpp").unwrap();
        assert_eq!(flat.incomplete, None);
    }

    /// Предки записываются без уровня доступа, тип перечисления предком не считается (#212).
    #[test]
    fn test_parse_cpp_bases() {
        let parser = CppParser::new();
        let source = r#"
class Base {};
class Child : public Base { };
struct Many final : Base, virtual public ns::Other, private Tpl<int> { };
enum class Color : int { Red };
"#;
        let result = parser.parse(source, "test.cpp").unwrap();
        let bases: Vec<(&str, Option<&str>)> = result
            .classes
            .iter()
            .map(|c| (c.name.as_str(), c.bases.as_deref()))
            .collect();
        assert_eq!(
            bases,
            [
                ("Base", None),
                ("Child", Some("Base")),
                ("Many", Some("Base, ns::Other, Tpl<int>")),
                ("Color", None),
            ]
        );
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

    /// Имя операции из запроса приводится к тому же виду, что пишет разбор.
    #[test]
    fn test_canonical_operator() {
        let canonical = crate::parser::c::canonical_operator;
        for (name, expected) in [
            ("operator <<", "operator<<"),
            (" operator  ++ ", "operator++"),
            ("Vec<T>::operator ( )", "Vec<T>::operator()"),
            (
                "operator std::map<int, char>",
                "operator std::map<int,char>",
            ),
            ("operator new []", "operator new[]"),
        ] {
            assert_eq!(canonical(name).as_deref(), Some(expected), "{name}");
        }
        for name in [
            "operator",
            "operator_name",
            "my_operator <<",
            "Каталог.operator <<",
        ] {
            assert_eq!(canonical(name), None, "{name}");
        }
    }

    /// Пробелы в имени операции её не раздваивают.
    #[test]
    fn test_parse_cpp_operator_spacing() {
        let parser = CppParser::new();
        let source = r#"
Out& operator <<(Out& out, T value) { return out; }
Out& operator<<(Out& out, U value) { return out; }
T& T::operator  ++ () { return *this; }
void* operator  new(size_t size) { return get(size); }
void operator delete [](void* p) { put(p); }
struct S { operator const char *() const { return text; } };
struct D { operator const  char* () const { return text; } };
S::operator unsigned  long() const { return 1; }
"#;
        let result = parser.parse(source, "test.cpp").unwrap();
        let names: Vec<&str> = result.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "operator<<",
                "operator<<",
                "operator++",
                "operator new",
                "operator delete[]",
                "operator const char*",
                "operator const char*",
                "operator unsigned long",
            ]
        );
    }
}
