use std::borrow::Cow;

use anyhow::{anyhow, Result};

use super::callee::callee_name;
use super::types::too_deep;
use super::types::PARSE_TIMEOUT_MS;
use super::types::{
    sha256_hex, ParseResult, ParsedCall, ParsedClass, ParsedFunction, ParsedImport, ParsedVariable,
};
use super::LanguageParser;

/// Парсер C-файлов на основе tree-sitter.
/// Функции — `function_definition`; «классы» для C — это `struct`/`union`/`enum`.
pub struct CParser;

impl Default for CParser {
    fn default() -> Self {
        Self::new()
    }
}

impl CParser {
    pub fn new() -> Self {
        CParser
    }
}

impl LanguageParser for CParser {
    fn language_name(&self) -> &str {
        "c"
    }

    fn file_extensions(&self) -> &[&str] {
        &["c", "h"]
    }

    fn parse(&self, source: &str, _file_path: &str) -> Result<ParseResult> {
        parse_c(source, false)
    }
}

fn node_text<'a>(node: tree_sitter::Node<'a>, source: &'a [u8]) -> &'a str {
    node.utf8_text(source).unwrap_or("")
}

fn find_child_by_kind<'a>(
    node: tree_sitter::Node<'a>,
    kind: &str,
) -> Option<tree_sitter::Node<'a>> {
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .find(|&child| child.kind() == kind);
    found
}

/// Извлечь комментарий-документацию перед объявлением: подряд идущие узлы
/// `comment` (`//` и `/* … */`) непосредственно над ним.
fn extract_doc(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = node.prev_sibling();
    while let Some(n) = cur {
        if n.kind() != "comment" {
            break;
        }
        lines.push(node_text(n, source).to_string());
        cur = n.prev_sibling();
    }
    if lines.is_empty() {
        None
    } else {
        lines.reverse();
        Some(lines.join("\n"))
    }
}

/// Рекурсивно найти первый потомок с заданным kind (обход в глубину, не дальше
/// `MAX_VISIT_DEPTH`: длинная цепочка деклараторов переполнила бы стек).
fn find_descendant_by_kind<'a>(
    node: tree_sitter::Node<'a>,
    kind: &str,
    depth: usize,
) -> Option<tree_sitter::Node<'a>> {
    if too_deep(depth) {
        return None;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == kind {
            return Some(child);
        }
        if let Some(found) = find_descendant_by_kind(child, kind, depth + 1) {
            return Some(found);
        }
    }
    None
}

/// Имя операции C++ в одном виде: `operator <<` и `operator<<` - одно имя. Пробел
/// остаётся только между словами: `operator new[]`, `operator const char*`.
fn operator_name(text: &str) -> String {
    let in_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut name = String::new();
    for part in text.split_whitespace() {
        if name.ends_with(in_word) && part.starts_with(in_word) {
            name.push(' ');
        }
        name.push_str(part);
    }
    name
}

/// Имя операции C++ из запроса в том виде, в каком его пишет разбор, вместе с классом
/// впереди: `Vec::operator ++`. `None` — это не операция.
pub(crate) fn canonical_operator(name: &str) -> Option<String> {
    let name = name.trim();
    let at = name.find("operator")?;
    let (owner, operator) = name.split_at(at);
    let tail = &operator["operator".len()..];
    let is_operator = (owner.is_empty() || owner.ends_with("::"))
        && !tail.trim().is_empty()
        && !tail.starts_with(|c: char| c.is_alphanumeric() || c == '_');
    is_operator.then(|| format!("{owner}{}", operator_name(operator)))
}

/// Извлечь имя из декларатора C: спускаемся через
/// function_declarator / pointer_declarator / parenthesized_declarator / array_declarator
/// до identifier / field_identifier, не глубже `MAX_VISIT_DEPTH`.
fn declarator_name(node: tree_sitter::Node, source: &[u8], depth: usize) -> Option<String> {
    if too_deep(depth) {
        return None;
    }
    match node.kind() {
        "identifier" | "field_identifier" | "type_identifier" => {
            Some(node_text(node, source).to_string())
        }
        "operator_name" => Some(operator_name(node_text(node, source))),
        // C++: `operator bool()`. Имя — всё до скобок с параметрами, вместе с
        // `const` и `*`: `operator const char*`.
        "operator_cast" => {
            let params = node
                .child_by_field_name("declarator")
                .and_then(|d| find_descendant_by_kind(d, "parameter_list", 0))?;
            let name = std::str::from_utf8(&source[node.start_byte()..params.start_byte()]).ok()?;
            Some(operator_name(name))
        }
        _ => {
            // `Vec<T>::operator=`: имя лежит в поле `name`, а левее - имя класса.
            let field = if node.kind() == "qualified_identifier" {
                "name"
            } else {
                "declarator"
            };
            let declarator = node.child_by_field_name(field);
            if let Some(d) = declarator {
                if let Some(name) = declarator_name(d, source, depth + 1) {
                    return Some(name);
                }
            }
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                // Второй обход того же декларатора удваивал бы работу на каждом уровне.
                if Some(child) == declarator {
                    continue;
                }
                if let Some(name) = declarator_name(child, source, depth + 1) {
                    return Some(name);
                }
            }
            None
        }
    }
}

struct VisitContext<'a> {
    source: &'a [u8],
    functions: Vec<ParsedFunction>,
    classes: Vec<ParsedClass>,
    imports: Vec<ParsedImport>,
    calls: Vec<ParsedCall>,
    variables: Vec<ParsedVariable>,
    is_cpp: bool,
}

impl<'a> VisitContext<'a> {
    fn new(source: &'a [u8], is_cpp: bool) -> Self {
        VisitContext {
            source,
            functions: Vec::new(),
            classes: Vec::new(),
            imports: Vec::new(),
            calls: Vec::new(),
            variables: Vec::new(),
            is_cpp,
        }
    }
}

fn visit_node(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    depth: usize,
) {
    // Предел глубины обхода — защита от переполнения стека (P-2)
    if too_deep(depth) {
        return;
    }

    match node.kind() {
        "function_definition" => {
            visit_function(node, ctx, class_name, current_func, depth);
        }
        "struct_specifier" | "union_specifier" | "enum_specifier" | "class_specifier" => {
            visit_record(node, ctx, depth);
        }
        "type_definition" => {
            visit_typedef(node, ctx, depth);
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, depth + 1);
            }
        }
        "call_expression" => {
            visit_call(node, ctx, current_func);
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, depth + 1);
            }
        }
        "preproc_include" => {
            visit_include(node, ctx);
        }
        _ => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, depth + 1);
            }
        }
    }
}

/// Слово языка, которое не бывает именем функции: управляющая конструкция или
/// встроенный тип.
fn is_reserved(name: &str) -> bool {
    matches!(
        name,
        "if" | "else"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "case"
            | "return"
            | "void"
            | "bool"
            | "char"
            | "short"
            | "int"
            | "long"
            | "float"
            | "double"
            | "signed"
            | "unsigned"
    )
}

fn visit_function(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;

    let declarator = node.child_by_field_name("declarator");
    let name = declarator
        .and_then(|d| declarator_name(d, source, 0))
        .unwrap_or_default();

    if name.is_empty() {
        return;
    }
    // `else if (b) {…}` сразу после `#else` грамматика отдаёт как функцию `if`
    // с типом `else`. Вызовы в нём принадлежат окружающей функции.
    if is_reserved(&name) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            visit_node(child, ctx, class_name, current_func, depth + 1);
        }
        return;
    }

    let qualified_name = class_name.map(|cn| format!("{}::{}", cn, name));

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    // Параметры — parameter_list внутри function_declarator
    let args = declarator
        .and_then(|d| find_descendant_by_kind(d, "parameter_list", 0))
        .map(|n| node_text(n, source).to_string());

    let return_type = node
        .child_by_field_name("type")
        .map(|n| node_text(n, source).to_string());

    let body_node = node.child_by_field_name("body");
    let body = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body);

    let docstring = extract_doc(node, source);

    ctx.functions.push(ParsedFunction {
        name: name.clone(),
        qualified_name,
        line_start,
        line_end,
        args,
        return_type,
        docstring,
        body,
        is_async: false,
        node_hash,
        ..Default::default()
    });

    if let Some(body_node) = body_node {
        let mut cursor = body_node.walk();
        for child in body_node.children(&mut cursor) {
            visit_node(child, ctx, class_name, Some(&name), depth + 1);
        }
    }
}

/// Предки класса C++ через запятую, без `public`, `private`, `virtual`:
/// `class A : public B, private ns::C<int>` → `B, ns::C<int>`.
/// У `enum class E : int` после двоеточия стоит тип, это другой узел.
fn base_classes(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let clause = find_child_by_kind(node, "base_class_clause")?;
    let mut cursor = clause.walk();
    let bases: Vec<&str> = clause
        .named_children(&mut cursor)
        .filter(|n| {
            matches!(
                n.kind(),
                "type_identifier" | "qualified_identifier" | "template_type"
            )
        })
        .map(|n| node_text(n, source))
        .collect();
    (!bases.is_empty()).then(|| bases.join(", "))
}

/// struct / union / enum / (C++) class — как «класс»
fn visit_record(node: tree_sitter::Node, ctx: &mut VisitContext, depth: usize) {
    let source = ctx.source;

    let name = node
        .child_by_field_name("name")
        .or_else(|| find_child_by_kind(node, "type_identifier"))
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if name.is_empty() {
        return; // анонимные записи пропускаем
    }

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;
    let body = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body);

    let docstring = extract_doc(node, source);

    ctx.classes.push(ParsedClass {
        name: name.clone(),
        line_start,
        line_end,
        bases: base_classes(node, source),
        docstring,
        body,
        node_hash,
    });

    // В C++ у класса/структуры есть тело с методами — рекурсивно обходим
    if ctx.is_cpp {
        if let Some(body_node) = node.child_by_field_name("body") {
            let mut cursor = body_node.walk();
            for child in body_node.children(&mut cursor) {
                visit_node(child, ctx, Some(&name), None, depth + 1);
            }
        }
    }
}

/// `typedef struct {…} Имя;` — имя типа стоит после тела, а сама запись часто
/// безымянная. Указатели (`*ИмяPtr`) и `typedef` без тела не в счёт.
fn visit_typedef(node: tree_sitter::Node, ctx: &mut VisitContext, depth: usize) {
    let source = ctx.source;
    let Some(record) = node.child_by_field_name("type").filter(|n| {
        matches!(
            n.kind(),
            "struct_specifier" | "union_specifier" | "enum_specifier" | "class_specifier"
        )
    }) else {
        return;
    };
    let Some(record_body) = record.child_by_field_name("body") else {
        return;
    };
    let tag = record
        .child_by_field_name("name")
        .map(|n| node_text(n, source));

    let mut cursor = node.walk();
    let names: Vec<&str> = node
        .children_by_field_name("declarator", &mut cursor)
        .filter(|n| n.kind() == "type_identifier")
        .map(|n| node_text(n, source))
        .filter(|name| Some(*name) != tag)
        .collect();

    let body = node_text(node, source);
    for name in &names {
        ctx.classes.push(ParsedClass {
            name: name.to_string(),
            line_start: node.start_position().row + 1,
            line_end: node.end_position().row + 1,
            bases: base_classes(record, source),
            docstring: extract_doc(node, source),
            body: body.to_string(),
            node_hash: sha256_hex(body),
        });
    }

    // Методы именованной записи обходит `visit_record`.
    if ctx.is_cpp && tag.is_none() {
        if let Some(name) = names.first() {
            let mut cursor = record_body.walk();
            for child in record_body.children(&mut cursor) {
                visit_node(child, ctx, Some(name), None, depth + 1);
            }
        }
    }
}

fn visit_call(node: tree_sitter::Node, ctx: &mut VisitContext, current_func: Option<&str>) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    let callee = match node
        .child_by_field_name("function")
        .and_then(|n| callee_name(n, source))
    {
        Some(name) => name,
        None => return,
    };
    // `static_cast<T>(x)` грамматика разбирает как вызов шаблона, но это
    // приведение типа, а не функция. Вызовы внутри скобок обходятся отдельно.
    if matches!(
        callee.as_str(),
        "static_cast" | "dynamic_cast" | "const_cast" | "reinterpret_cast"
    ) {
        return;
    }
    // `short()` и `unsigned(x)` — приведение к встроенному типу.
    if is_reserved(&callee) {
        return;
    }

    let caller = current_func.unwrap_or("<module>").to_string();
    ctx.calls.push(ParsedCall {
        caller,
        callee,
        line,
    });
}

fn visit_include(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    let path = node
        .child_by_field_name("path")
        .or_else(|| find_child_by_kind(node, "string_literal"))
        .or_else(|| find_child_by_kind(node, "system_lib_string"))
        .map(|n| node_text(n, source).to_string());

    ctx.imports.push(ParsedImport {
        module: path,
        name: None,
        alias: None,
        line,
        kind: "include".to_string(),
    });
}

/// Текст для грамматики: пробелы в конце строк препроцессора перенесены за конец
/// строки. Иначе после `#define X ` значением макроса становится следующая строка,
/// и её `#include` или функция теряются. Смещения и номера строк не меняются.
fn without_directive_tails(source: &str) -> Cow<'_, [u8]> {
    let mut text = Cow::Borrowed(source.as_bytes());
    let mut start = 0;
    for line in source.split_inclusive('\n') {
        let end = start + line.len();
        if line.trim_start_matches([' ', '\t']).starts_with('#') {
            let body = line.trim_end_matches(['\r', '\n']);
            let kept = body.trim_end_matches([' ', '\t']);
            // После `\` пробел отделяет её от конца строки: это не перенос.
            if body.len() < line.len() && kept.len() < body.len() && !kept.ends_with('\\') {
                text.to_mut()[start + kept.len()..end].rotate_left(body.len() - kept.len());
            }
        }
        start = end;
    }
    text
}

/// Общая точка входа для C и C++ (`is_cpp` управляет обходом тел классов).
pub(crate) fn parse_c(source: &str, is_cpp: bool) -> Result<ParseResult> {
    let mut ts_parser = tree_sitter::Parser::new();
    let lang = if is_cpp {
        tree_sitter_cpp::LANGUAGE.into()
    } else {
        tree_sitter_c::LANGUAGE.into()
    };
    ts_parser
        .set_language(&lang)
        .map_err(|e| anyhow!("Ошибка установки языка tree-sitter (C/C++): {}", e))?;

    // Дедлайн разбора — страховка от нелинейной деградации tree-sitter на
    // патологическом вводе (минифицированные и сгенерированные файлы).
    #[allow(deprecated)]
    ts_parser.set_timeout_micros(PARSE_TIMEOUT_MS * 1000);

    let tree = ts_parser
        .parse(without_directive_tails(source), None)
        .ok_or_else(|| anyhow!("tree-sitter не смог распарсить файл"))?;

    let root = tree.root_node();
    let source_bytes = source.as_bytes();
    let lines_total = source.lines().count();

    let mut ctx = VisitContext::new(source_bytes, is_cpp);
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        visit_node(child, &mut ctx, None, None, 0);
    }

    Ok(ParseResult {
        functions: ctx.functions,
        classes: ctx.classes,
        imports: ctx.imports,
        calls: ctx.calls,
        variables: ctx.variables,
        lines_total,
        incomplete: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::LanguageParser;

    #[test]
    fn test_parse_c_function() {
        let parser = CParser::new();
        let source = r#"
int add(int a, int b) {
    return a + b;
}
"#;
        let result = parser.parse(source, "test.c").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "add");
    }

    /// Имя из `typedef struct {…} Имя;` — имя типа, как у `struct Имя {…}`.
    #[test]
    fn test_parse_c_typedef_record() {
        let source = "/* Точка */\ntypedef struct {\n    int x;\n} Point;\n\
                      typedef struct Tag { int c; } Named;\n\
                      typedef struct Same { int c; } Same;\n\
                      typedef enum { A, B } Kind;\n\
                      typedef union { int i; float f; } Value, *ValuePtr;\n\
                      typedef struct Later Later;\n\
                      typedef int Number;\n\
                      struct { int q; } variable;\n";
        for parsed in [
            parse_c(source, false).unwrap(),
            parse_c(source, true).unwrap(),
        ] {
            let mut names: Vec<&str> = parsed.classes.iter().map(|c| c.name.as_str()).collect();
            names.sort();
            assert_eq!(
                names,
                ["Kind", "Later", "Named", "Point", "Same", "Tag", "Value"]
            );
            let point = parsed.classes.iter().find(|c| c.name == "Point").unwrap();
            assert_eq!((point.line_start, point.line_end), (2, 4));
            assert_eq!(point.docstring.as_deref(), Some("/* Точка */"));
            assert!(point.body.ends_with("} Point;"), "{}", point.body);
        }
    }

    /// Методы безымянной структуры C++ принадлежат имени из `typedef`.
    #[test]
    fn test_parse_cpp_typedef_record_methods() {
        let source = "typedef struct {\n    int x;\n    int twice() { return dbl(x); }\n} Box;\n";
        let parsed = parse_c(source, true).unwrap();
        assert_eq!(parsed.functions.len(), 1);
        assert_eq!(
            parsed.functions[0].qualified_name.as_deref(),
            Some("Box::twice")
        );
        assert_eq!(parsed.calls.len(), 1);
        assert_eq!(parsed.calls[0].caller, "twice");
    }

    /// P-5: в C комментарий перед объявлением раньше не извлекался вовсе.
    #[test]
    fn test_parse_c_doc_comment() {
        let parser = CParser::new();
        let source = "/* Складывает два числа. */\nint add(int a, int b) {\n    return a + b;\n}\n";
        let result = parser.parse(source, "test.c").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert!(
            result.functions[0]
                .docstring
                .as_deref()
                .unwrap_or("")
                .contains("Складывает"),
            "комментарий не извлечён: {:?}",
            result.functions[0].docstring
        );
    }

    #[test]
    fn test_parse_c_struct_and_call() {
        let parser = CParser::new();
        let source = r#"
struct Point {
    int x;
    int y;
};

void run() {
    do_work();
}
"#;
        let result = parser.parse(source, "test.c").unwrap();
        assert!(result.classes.iter().any(|c| c.name == "Point"));
        assert!(result.calls.iter().any(|c| c.callee == "do_work"));
    }

    /// Пробел после `#define` без значения не съедает следующую строку.
    #[test]
    fn test_parse_c_line_after_define_with_trailing_space() {
        let parser = CParser::new();
        let source = "#define GUARD_H \n#include \"after.h\"\n#define EMPTY()\t\r\n\
                      #include <crlf.h>\r\n#define NOTHING \nint add(int a) {\n\
                      #define INNER \n    return sub(a);\n}\n";
        let result = parser.parse(source, "test.c").unwrap();
        let imports: Vec<_> = result
            .imports
            .iter()
            .map(|i| (i.module.as_deref().unwrap(), i.line))
            .collect();
        assert_eq!(imports, [("\"after.h\"", 2), ("<crlf.h>", 4)]);
        assert_eq!(result.functions.len(), 1);
        let add = &result.functions[0];
        assert_eq!((add.name.as_str(), add.line_start), ("add", 6));
        assert_eq!(
            add.body,
            source[source.find("int add").unwrap()..].trim_end()
        );
        assert_eq!(result.calls.len(), 1);
        assert_eq!(result.calls[0].callee, "sub");
    }

    #[test]
    fn test_parse_c_include() {
        let parser = CParser::new();
        let source = "#include <stdio.h>\n#include \"local.h\"\n";
        let result = parser.parse(source, "test.c").unwrap();
        assert!(result.imports.len() >= 2);
        assert_eq!(result.imports[0].kind, "include");
    }
}
