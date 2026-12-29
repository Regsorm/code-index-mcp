pub mod bsl;
pub mod c;
pub mod c_sharp;
/// Извлечение имени вызываемой функции из узла-выражения — общее для языков
pub mod callee;
pub mod cpp;
pub mod go;
pub mod html;
pub mod java;
pub mod javascript;
pub mod php;
pub mod python;
pub mod ruby;
pub mod rust_lang;
pub mod swift;
pub mod text;
pub mod types;
pub mod typescript;
/// Парсер XML-выгрузок 1С (quick-xml, не tree-sitter)
/// Не регистрируется в ParserRegistry — вызывается напрямую из indexer
pub mod xml_1c;

use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use types::ParseResult;

/// Универсальный интерфейс парсера языка программирования
pub trait LanguageParser: Send + Sync {
    /// Название языка
    fn language_name(&self) -> &str;

    /// Расширения файлов, поддерживаемые парсером
    fn file_extensions(&self) -> &[&str];

    /// Парсинг исходного кода файла
    fn parse(&self, source: &str, file_path: &str) -> Result<ParseResult>;

    /// Разбор с защитой от заведомо непригодного ввода.
    ///
    /// Файл с NUL-байтом в первых килобайтах — не исходник (артефакт сборки,
    /// защищённый модуль поставщика 1С и т.п.), и tree-sitter на нём деградирует
    /// нелинейно. Такой файл отдаём пустым результатом, не запуская грамматику.
    /// Точки индексации зовут именно этот метод — тогда защита работает для всех
    /// языков, а не только для того, где она однажды понадобилась.
    fn parse_guarded(&self, source: &str, file_path: &str) -> Result<ParseResult> {
        if types::looks_binary(source) {
            return Ok(types::empty_parse_result(source));
        }
        types::take_too_deep();
        let mut result = self.parse(source, file_path)?;
        if types::take_too_deep() && result.incomplete.is_none() {
            result.incomplete = Some(Box::new(types::ParseIncomplete {
                reason: types::PARSE_TOO_DEEP.to_string(),
                line: None,
                missing: Vec::new(),
            }));
        }
        Ok(result)
    }
}

/// Реестр парсеров — хранит активные парсеры, индексированные по расширению файла.
/// Используем Arc<dyn LanguageParser>, чтобы один парсер мог обслуживать
/// несколько расширений без дублирования.
pub struct ParserRegistry {
    parsers: HashMap<String, Arc<dyn LanguageParser>>,
}

impl ParserRegistry {
    /// Создать реестр со всеми доступными парсерами
    pub fn new_all() -> Self {
        let mut registry = Self {
            parsers: HashMap::new(),
        };
        registry.register(Arc::new(python::PythonParser::new()));
        registry.register(Arc::new(javascript::JavaScriptParser::new()));
        registry.register(Arc::new(typescript::TypeScriptParser::new()));
        registry.register(Arc::new(java::JavaParser::new()));
        registry.register(Arc::new(rust_lang::RustParser::new()));
        registry.register(Arc::new(go::GoParser::new()));
        registry.register(Arc::new(bsl::BslParser::new()));
        registry.register(Arc::new(php::PhpParser::new()));
        // C++ регистрируем ПОСЛЕ C — заголовки `.h` достаются C++-парсеру.
        // Он надмножество: тот же обход с is_cpp=true, плюс классы и namespace.
        registry.register(Arc::new(c::CParser::new()));
        registry.register(Arc::new(cpp::CppParser::new()));
        registry.register(Arc::new(c_sharp::CSharpParser::new()));
        registry.register(Arc::new(ruby::RubyParser::new()));
        registry.register(Arc::new(swift::SwiftParser::new()));
        registry.register(Arc::new(html::HtmlParser::new()));
        registry
    }

    /// Создать реестр только с указанными языками.
    ///
    /// HTML регистрируется **всегда** дополнительно к указанному `language`
    /// (HTML встречается в любом репо как шаблоны/ассеты — templates, generated
    /// docs, sphinx-output, vue/svelte single-file-components и т.п. — но
    /// никогда не указывается как «основной язык» репо в daemon.toml).
    pub fn from_languages(languages: &[String]) -> Self {
        let mut registry = Self {
            parsers: HashMap::new(),
        };
        for lang in languages {
            match lang.as_str() {
                "python" => registry.register(Arc::new(python::PythonParser::new())),
                "javascript" => {
                    // JS-парсер обрабатывает .js и .jsx
                    registry.register(Arc::new(javascript::JavaScriptParser::new()));
                }
                "typescript" => {
                    // TS-парсер обрабатывает .ts и .tsx
                    registry.register(Arc::new(typescript::TypeScriptParser::new()));
                }
                "java" => registry.register(Arc::new(java::JavaParser::new())),
                "rust" => registry.register(Arc::new(rust_lang::RustParser::new())),
                "go" => registry.register(Arc::new(go::GoParser::new())),
                "bsl" => registry.register(Arc::new(bsl::BslParser::new())),
                "php" => registry.register(Arc::new(php::PhpParser::new())),
                "c" => registry.register(Arc::new(c::CParser::new())),
                "cpp" => registry.register(Arc::new(cpp::CppParser::new())),
                "csharp" => registry.register(Arc::new(c_sharp::CSharpParser::new())),
                "ruby" => registry.register(Arc::new(ruby::RubyParser::new())),
                "swift" => registry.register(Arc::new(swift::SwiftParser::new())),
                "html" => {} // ниже регистрируется безусловно
                // Опечатка в конфигурации иначе молчит: файлы языка попадут в
                // категорию кода, но разобраны не будут — ни функций, ни вызовов
                // при внешне исправном индексе.
                other => tracing::warn!(
                    "неизвестный язык '{other}' в списке языков — парсер не зарегистрирован, \
                     файлы этого языка останутся без функций и вызовов"
                ),
            }
        }
        // HTML — универсальный ассет; всегда подгружаем (даже если не упомянут).
        registry.register(Arc::new(html::HtmlParser::new()));
        registry
    }

    /// Зарегистрировать парсер: добавить по всем его расширениям
    fn register(&mut self, parser: Arc<dyn LanguageParser>) {
        for ext in parser.file_extensions() {
            self.parsers.insert(ext.to_string(), Arc::clone(&parser));
        }
    }

    /// Получить парсер по расширению файла
    pub fn get_parser(&self, extension: &str) -> Option<&dyn LanguageParser> {
        self.parsers.get(extension).map(|p| p.as_ref())
    }

    /// Список всех поддерживаемых расширений
    pub fn supported_extensions(&self) -> Vec<&str> {
        self.parsers.keys().map(|k| k.as_str()).collect()
    }
}

/// Получить парсер по расширению файла (обратная совместимость).
/// Предпочтительно использовать ParserRegistry::new_all().
pub fn get_parser_for_extension(ext: &str) -> Option<Box<dyn LanguageParser>> {
    match ext {
        "py" => Some(Box::new(python::PythonParser::new())),
        "js" | "jsx" => Some(Box::new(javascript::JavaScriptParser::new())),
        "ts" | "tsx" => Some(Box::new(typescript::TypeScriptParser::new())),
        "java" => Some(Box::new(java::JavaParser::new())),
        "rs" => Some(Box::new(rust_lang::RustParser::new())),
        "go" => Some(Box::new(go::GoParser::new())),
        "bsl" | "os" => Some(Box::new(bsl::BslParser::new())),
        "php" | "php5" | "phtml" => Some(Box::new(php::PhpParser::new())),
        "c" => Some(Box::new(c::CParser::new())),
        // `.h` — за C++-парсером: он надмножество C и разбирает оба варианта
        "h" | "cpp" | "cxx" | "cc" | "hpp" | "hxx" | "hh" => Some(Box::new(cpp::CppParser::new())),
        "cs" => Some(Box::new(c_sharp::CSharpParser::new())),
        "rb" => Some(Box::new(ruby::RubyParser::new())),
        "swift" => Some(Box::new(swift::SwiftParser::new())),
        "html" | "htm" => Some(Box::new(html::HtmlParser::new())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Тысячи вложенных объявлений не переполняют стек (issue #198), а верх файла
    /// разобран.
    #[test]
    fn deep_nesting_does_not_overflow_stack() {
        let nest = |open: &str, mid: &str, close: &str| {
            format!("{}{mid}{}", open.repeat(3000), close.repeat(3000))
        };
        let reg = ParserRegistry::new_all();
        for (ext, source) in [
            ("cpp", nest("struct A{", "", "};")),
            ("cpp", nest("typedef struct{", "", "}A;")),
            ("c", nest("struct A{", "int a;", "}b;")),
            ("c", format!("int {}f(){{}}", "*".repeat(20000))),
            ("c", format!("int {}(void){{}}", nest("(*", "f", ")"))),
            ("cs", nest("class A{", "", "}")),
            (
                "java",
                format!(
                    "class A{{void m(){{{}}}}}",
                    nest("new B(){void m(){", "g();", "}};")
                ),
            ),
            ("js", nest("function f(){", "g();", "}")),
            ("ts", nest("function f(){", "g();", "}")),
            (
                "php",
                format!("<?php {}", nest("function f(){", "g();", "}")),
            ),
            (
                "php",
                format!(
                    "<?php {}",
                    nest("$a=new class{function m(){", "g();", "}};")
                ),
            ),
            ("rb", nest("def f\n", "g()\n", "end\n")),
            ("rs", nest("fn f(){", "g();", "}")),
            ("swift", nest("func f(){", "g()", "}")),
        ] {
            let parser = reg.get_parser(ext).unwrap();
            // Сам разбор может упереться в предел времени — важно, что процесс жив.
            if let Ok(parsed) = parser.parse(&source, &format!("a.{ext}")) {
                if !source.starts_with("int") {
                    assert!(
                        !parsed.functions.is_empty() || !parsed.classes.is_empty(),
                        "{ext}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_parser_registry_new_all() {
        let reg = ParserRegistry::new_all();
        assert!(
            reg.get_parser("py").is_some(),
            "Python парсер должен быть в реестре"
        );
        assert!(
            reg.get_parser("js").is_some(),
            "JavaScript парсер должен быть в реестре"
        );
        assert!(
            reg.get_parser("jsx").is_some(),
            "JSX парсер должен быть в реестре"
        );
        assert!(
            reg.get_parser("ts").is_some(),
            "TypeScript парсер должен быть в реестре"
        );
        assert!(
            reg.get_parser("tsx").is_some(),
            "TSX парсер должен быть в реестре"
        );
        assert!(
            reg.get_parser("java").is_some(),
            "Java парсер должен быть в реестре"
        );
        assert!(
            reg.get_parser("rs").is_some(),
            "Rust парсер должен быть в реестре"
        );
        assert!(
            reg.get_parser("unknown").is_none(),
            "Неизвестное расширение должно давать None"
        );
    }

    #[test]
    fn test_parser_registry_from_languages() {
        let reg = ParserRegistry::from_languages(&["python".to_string()]);
        assert!(
            reg.get_parser("py").is_some(),
            "Python должен быть при явном указании"
        );
        assert!(
            reg.get_parser("js").is_none(),
            "JS не должен быть — не указан"
        );
        assert!(
            reg.get_parser("ts").is_none(),
            "TS не должен быть — не указан"
        );
        assert!(
            reg.get_parser("java").is_none(),
            "Java не должен быть — не указан"
        );
    }

    #[test]
    fn test_parser_registry_from_languages_js_ts() {
        let reg =
            ParserRegistry::from_languages(&["javascript".to_string(), "typescript".to_string()]);
        assert!(reg.get_parser("js").is_some());
        assert!(reg.get_parser("jsx").is_some());
        assert!(reg.get_parser("ts").is_some());
        assert!(reg.get_parser("tsx").is_some());
        assert!(reg.get_parser("py").is_none());
    }

    #[test]
    fn test_parser_registry_unknown_language() {
        // Неизвестный язык не должен вызывать панику
        let reg = ParserRegistry::from_languages(&[
            "rust".to_string(),
            "go".to_string(),
            "cobol".to_string(),
        ]);
        // Rust поддерживается — .rs должен найтись
        assert!(reg.get_parser("rs").is_some());
        // Go теперь поддерживается — .go должен найтись
        assert!(reg.get_parser("go").is_some());
        // Неизвестный язык — None
        assert!(reg.get_parser("cob").is_none());
    }

    /// Реестр строится из `IndexConfig::languages`, а не из `[[paths]] language`
    /// в daemon.toml. Если язык добавлен в `from_languages`, но забыт в списке
    /// по умолчанию — файлы попадут в code-категорию, но парситься не будут
    /// (молча, без ошибки). Тест держит оба списка в согласии.
    #[test]
    fn default_languages_cover_all_parsers() {
        let reg = ParserRegistry::from_languages(&crate::indexer::config::default_languages());
        for ext in [
            "py", "js", "ts", "java", "rs", "go", "bsl", "php", "c", "h", "cpp", "hpp", "cs", "rb",
            "swift", "html",
        ] {
            assert!(
                reg.get_parser(ext).is_some(),
                ".{} должен парситься при языках по умолчанию",
                ext
            );
        }
    }

    #[test]
    fn test_get_parser_for_extension_compat() {
        // Функция обратной совместимости
        assert!(get_parser_for_extension("py").is_some());
        assert!(get_parser_for_extension("js").is_some());
        assert!(get_parser_for_extension("ts").is_some());
        assert!(get_parser_for_extension("java").is_some());
        assert!(get_parser_for_extension("cpp").is_some());
        assert!(get_parser_for_extension("cs").is_some());
        assert!(get_parser_for_extension("rb").is_some());
        assert!(get_parser_for_extension("swift").is_some());
        assert!(get_parser_for_extension("cob").is_none());
    }

    /// Вызовы вне тел функций и имена, которые объявляют не только функции и классы:
    /// значения параметров, базовые типы, псевдонимы, группы переменных.
    #[test]
    fn calls_outside_bodies_and_rare_declarations_are_kept() {
        type Row<'a> = (&'a str, &'a str, &'a str, &'a str, &'a str, &'a str);
        // Расширение, текст, вызовы `кто>кого`, функции, типы, переменные.
        let rows: [Row; 12] = [
            (
                "py",
                "def f(a=load()) -> kind(int):\n    body()\nclass A(base(), metaclass=meta()):\n    pass\n\
                 type Alias = int\na, b = 1, 2\nc = d = 3\nif c:\n    e = 4\n\
                 type(c).x = made()\nprint(1, *c.parts())\n",
                "<module>>base <module>>kind <module>>load <module>>made <module>>meta <module>>parts <module>>print <module>>type f>body",
                "f",
                "A Alias",
                "a b c d e",
            ),
            (
                "js",
                "function f(a = load()) {}\nclass A extends mixin(B) { [key()]() {} }\n\
                 exports.g = function () { inner(); };\nconst o = { h: () => deep() };\n",
                "<module>>key <module>>mixin f>load g>inner h>deep",
                "[key()] f g h",
                "A",
                "o",
            ),
            (
                "ts",
                "declare function ext(a: string): void;\n\
                 function over(a: string): void;\nfunction over(a: any) {}\n\
                 namespace N { export function f(a = load()) {} }\n\
                 abstract class A extends mixin(B) { abstract m(): void; }\n@deco(arg()) class C {}\n\
                 exports.g = function () { inner(); };\n",
                "<module>>arg <module>>deco <module>>mixin f>load g>inner",
                "ext f g m over",
                "A C N",
                "",
            ),
            (
                "go",
                "package a\ntype ID int\ntype H func(int) error\nvar (\n\tx = 1\n\ty, z = 2, 3\n)\n\
                 func f() { Load[int](1); p.Get[Row](x); Two[a, b](x); handlers[i](2); _ = []byte(s) }\n",
                "f>Get f>Load f>Two",
                "f",
                "H ID",
                "x y z",
            ),
            (
                "rs",
                "type Id = u32;\ntrait T { type Out; }\nimpl T for u8 { type Out = u8; }\n",
                "",
                "",
                "Id T",
                "",
            ),
            (
                "c",
                "typedef int Id;\ntypedef int (*Cb)(int);\n",
                "",
                "",
                "Cb Id",
                "",
            ),
            (
                "cpp",
                "using Id = int;\nstruct A : B { A(int a) : B(load(a)), m(make()) {} void g(int a = dflt()) {} };\n\
                 int h() { return x.template get<int>(); }\n",
                "A>load A>make g>dflt h>get",
                "A g h",
                "A Id",
                "",
            ),
            (
                "cs",
                "delegate int H(int a);\nclass A { event System.Action Done;\n\
                 int f() { Load<int>(1); return a?.Get().B(); } }\n",
                "f>B f>Get f>Load",
                "f",
                "A H",
                "Done",
            ),
            (
                "php",
                "<?php\nconst LIMIT = 5;\nclass A { const MAX = 1; function f() { \\Ns\\run(); } }\n",
                "f>run",
                "f",
                "A",
                "LIMIT MAX",
            ),
            (
                "rb",
                "class A < base(1)\n  LIMIT = 5\n  def f(a = init()) = body(a)\nend\nx, y = 1, 2\n",
                "<module>>base f>body f>init",
                "f",
                "A",
                "LIMIT x y",
            ),
            (
                "swift",
                "typealias ID = Int\nfunc f(a: Int = load()) {}\n",
                "f>load",
                "f",
                "ID",
                "",
            ),
            (
                "java",
                "class A { static final int SIZE = load(); }\n@interface Mark {}\n",
                "<module>>load",
                "",
                "A Mark",
                "SIZE",
            ),
        ];
        let sorted = |mut names: Vec<String>| {
            names.sort();
            names.join(" ")
        };
        for (ext, source, calls, functions, types, variables) in rows {
            let parser = get_parser_for_extension(ext).unwrap();
            let r = parser.parse(source, &format!("a.{ext}")).unwrap();
            let got = (
                sorted(
                    r.calls
                        .iter()
                        .map(|c| format!("{}>{}", c.caller, c.callee))
                        .collect(),
                ),
                sorted(r.functions.iter().map(|f| f.name.clone()).collect()),
                sorted(r.classes.iter().map(|c| c.name.clone()).collect()),
                sorted(r.variables.iter().map(|v| v.name.clone()).collect()),
            );
            let want = (
                calls.into(),
                functions.into(),
                types.into(),
                variables.into(),
            );
            assert_eq!(got, want, ".{ext}");
        }
    }

    /// Стек потока для глубокой вложенности. Файлы разбирают потоки rayon и
    /// `spawn_blocking`, у них 2 МБ: в сборке с оптимизацией проверяется этот стек.
    /// В отладочной кадры в разы крупнее, там проверяется сам предел глубины.
    const STACK: usize = if cfg!(debug_assertions) {
        16 << 20
    } else {
        2 << 20
    };

    /// Число уровней, при котором предел глубины уже виден.
    const DEEP: usize = types::MAX_VISIT_DEPTH + 100;

    /// Переполнение стека - не паника, а конец процесса. Что разбиралось, видно
    /// только по имени потока.
    fn on_parse_stack(name: &str, check: impl FnOnce() + Send) {
        std::thread::scope(|scope| {
            let thread = std::thread::Builder::new()
                .name(name.to_string())
                .stack_size(STACK)
                .spawn_scoped(scope, check)
                .unwrap();
            if let Err(panic) = thread.join() {
                std::panic::resume_unwind(panic);
            }
        });
    }

    /// `n` вложенных объявлений на языке с расширением `ext`.
    fn nested_declarations(ext: &str, n: usize) -> String {
        let nested = |open: &str, close: &str| format!("{}{}", open.repeat(n), close.repeat(n));
        match ext {
            "c" => nested("void f(){", "}"),
            "cpp" => nested("struct A{", "};"),
            "cs" | "swift" => nested("class A{", "}"),
            "php" => format!("<?php {}", nested("function f(){", "}")),
            "rb" => nested("class A\n", "end\n"),
            "java" => nested("class A{void f(){", "}}"),
            "rs" => nested("fn f(){", "}"),
            // `if` добавляет глубину без лишних отступов: число отступов, которое
            // помнит грамматика Python, само ограничено.
            "py" => (0..n)
                .map(|i| format!("{0}if 1:\n{0} def f():\n", "  ".repeat(i)))
                .chain([format!("{}pass\n", "  ".repeat(n))])
                .collect(),
            _ => nested("function f(){", "}"),
        }
    }

    /// Вложенные объявления раньше начинали счёт глубины заново, и файл в
    /// десятки килобайт переполнял стек потока вместе со всем процессом.
    #[test]
    fn deeply_nested_declarations_do_not_overflow_the_stack() {
        for ext in [
            "c", "cpp", "cs", "php", "rb", "swift", "java", "js", "ts", "rs", "py",
        ] {
            on_parse_stack(&format!("nested .{ext}"), || {
                let parser = get_parser_for_extension(ext).unwrap();
                let declared = |n: usize| {
                    let source = nested_declarations(ext, n);
                    let result = parser.parse(&source, "deep").unwrap();
                    result.functions.len().max(result.classes.len())
                };
                assert_eq!(declared(50), 50, ".{ext}: обычная вложенность");
                // У Python на объявление три уровня дерева: `if`, блок, `def`.
                let n = if ext == "py" { 240 } else { DEEP };
                let deep = declared(n);
                assert!((50..n).contains(&deep), ".{ext}: {deep} из {n}");
            });
        }
    }

    /// Имя функции C ищется в деклараторе своей рекурсией.
    #[test]
    fn deeply_nested_c_declarator_does_not_overflow_the_stack() {
        let parser = get_parser_for_extension("c").unwrap();
        for (open, close) in [("(", ")"), ("*", "")] {
            let source = |n: usize| {
                format!(
                    "int {}f{}(void) {{ g(); }}\nint ok(void) {{ return 0; }}\n",
                    open.repeat(n),
                    close.repeat(n)
                )
            };
            let shallow = parser.parse(&source(50), "a.c").unwrap();
            let names: Vec<_> = shallow.functions.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, ["f", "ok"], "{open}");
            let deep = parser.parse(&source(20_000), "a.c").unwrap();
            assert!(deep.functions.iter().all(|f| f.name != "f"), "{open}");
        }
    }

    /// Методы, стрелочные функции и макросы обходятся своими ветками, счёт
    /// глубины продолжается и в них.
    #[test]
    fn deeply_nested_methods_arrows_and_macros_do_not_overflow_the_stack() {
        for (ext, before, open, close, after) in [
            ("js", "", "class A{f(){", "}}", ""),
            ("ts", "", "class A{f(){", "}}", ""),
            ("js", "", "const f=()=>{", "}", ""),
            ("js", "", "a.f=function(){", "}", ""),
            ("ts", "", "a.f=function(){", "}", ""),
            ("js", "", "a={f:()=>{", "}}", ""),
            ("ts", "", "a={f:()=>{", "}}", ""),
            ("ts", "", "const f=()=>{", "}", ""),
            ("rs", "fn m(){ call!(", "g(", ")", "); }"),
        ] {
            on_parse_stack(&format!("nested .{ext} {open}"), || {
                let parser = get_parser_for_extension(ext).unwrap();
                let found = |n: usize| {
                    let source = format!("{before}{}{}{after}", open.repeat(n), close.repeat(n));
                    let result = parser.parse(&source, "deep").unwrap();
                    if ext == "rs" {
                        result.calls.len()
                    } else {
                        result.functions.len()
                    }
                };
                assert_eq!(found(50), 50, ".{ext} {open}: обычная вложенность");
                let deep = found(DEEP);
                assert!((50..DEEP).contains(&deep), ".{ext} {open}: {deep}");
            });
        }
    }
}
