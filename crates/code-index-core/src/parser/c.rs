use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::LazyLock;

use anyhow::{anyhow, Result};
use regex::bytes::{Captures, Regex, RegexBuilder};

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
}

impl<'a> VisitContext<'a> {
    fn new(source: &'a [u8]) -> Self {
        VisitContext {
            source,
            functions: Vec::new(),
            classes: Vec::new(),
            imports: Vec::new(),
            calls: Vec::new(),
            variables: Vec::new(),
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
            visit_record(node, ctx, class_name, depth);
        }
        "type_definition" | "alias_declaration" => {
            visit_type_name(node, ctx, class_name, current_func, depth);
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
    // Рядом с ошибкой разбора функцией становятся и `namespace detail {…}`, и условие
    // `requires(…) {…}` перед телом.
    let kind = node
        .child_by_field_name("type")
        .map(|n| node_text(n, source));
    let not_a_function = match kind {
        Some(kind) => kind == "namespace",
        None => name == "requires",
    };
    if is_reserved(&name) || not_a_function {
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

    visit_outside_body(node, ctx, class_name, &name, depth);

    if let Some(body_node) = body_node {
        let mut cursor = body_node.walk();
        for child in body_node.children(&mut cursor) {
            visit_node(child, ctx, class_name, Some(&name), depth + 1);
        }
    }
}

/// Вне тела вызывают список инициализации конструктора и значения параметров.
/// Остальное объявление не обходится: `struct A *a` в параметрах — не новый тип.
/// Отдельно от обхода самой функции: её кадр повторяется на каждом уровне вложенности.
fn visit_outside_body(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    name: &str,
    depth: usize,
) {
    if let Some(list) = find_child_by_kind(node, "field_initializer_list") {
        visit_node(list, ctx, class_name, Some(name), depth + 1);
    }
    let Some(parameters) = node
        .child_by_field_name("declarator")
        .and_then(|d| find_descendant_by_kind(d, "parameter_list", 0))
    else {
        return;
    };
    let mut cursor = parameters.walk();
    for parameter in parameters.named_children(&mut cursor) {
        if let Some(value) = parameter.child_by_field_name("default_value") {
            visit_node(value, ctx, class_name, Some(name), depth + 1);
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

/// struct / union / enum / (C++) class — как «класс». Безымянная запись своей строки не
/// даёт, но её тело обходится: методы C++ и вложенные записи обоих языков принадлежат
/// `owner`.
fn visit_record(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    owner: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;
    let name = node
        .child_by_field_name("name")
        .or_else(|| find_child_by_kind(node, "type_identifier"))
        .map(|n| node_text(n, source))
        .filter(|name| !name.is_empty());
    if let Some(name) = name {
        push_class(node, name, node, ctx);
    }
    if let Some(body_node) = node.child_by_field_name("body") {
        let mut cursor = body_node.walk();
        for child in body_node.children(&mut cursor) {
            visit_node(child, ctx, name.or(owner), None, depth + 1);
        }
    }
}

/// Записать тип `name`: `node` — объявление целиком, `record` — сама запись. Отдельно от
/// обхода, чтобы не занимать стек на каждом уровне вложенности.
fn push_class(
    node: tree_sitter::Node,
    name: &str,
    record: tree_sitter::Node,
    ctx: &mut VisitContext,
) {
    let source = ctx.source;
    let body = node_text(node, source);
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

/// Запись с телом в узле типа: `struct {…}`, `union {…}`, `enum {…}`.
fn record_with_body(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    node.child_by_field_name("type").filter(|n| {
        matches!(
            n.kind(),
            "struct_specifier" | "union_specifier" | "enum_specifier" | "class_specifier"
        ) && n.child_by_field_name("body").is_some()
    })
}

/// `typedef struct {…} Имя;` и `using Имя = struct {…};` — имя типа стоит вне самой
/// записи, а она часто безымянная: тогда её методы принадлежат первому имени.
fn visit_type_name(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    depth: usize,
) {
    let holder = match node.kind() {
        "alias_declaration" => node.child_by_field_name("type"),
        _ => Some(node),
    };
    let record = holder.and_then(record_with_body);
    // `typedef int UserId;` и `using UserId = int;`, в том числе внутри класса. Псевдоним
    // внутри функции — её часть, а `typedef struct A A;` второго имени не даёт.
    if record.is_none() && current_func.is_none() {
        push_alias(node, ctx);
    }
    let first = record.and_then(|r| push_type_names(node, r, ctx));
    let owner = first.as_deref().or(class_name);
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match record {
            Some(r) if child == r || Some(child) == holder => visit_record(r, ctx, owner, depth),
            _ => visit_node(child, ctx, class_name, current_func, depth + 1),
        }
    }
}

/// Псевдоним типа без тела структуры.
fn push_alias(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;
    let field = match node.kind() {
        "alias_declaration" => "name",
        _ => "declarator",
    };
    let tag = node
        .child_by_field_name("type")
        .and_then(|t| t.child_by_field_name("name"))
        .map(|n| node_text(n, source));
    let mut cursor = node.walk();
    let names: Vec<String> = node
        .children_by_field_name(field, &mut cursor)
        .filter_map(|n| match n.kind() {
            "type_identifier" => Some(node_text(n, source).to_string()),
            _ => declarator_name(n, source, 0),
        })
        .filter(|name| !name.is_empty() && !is_reserved(name) && Some(name.as_str()) != tag)
        .collect();
    for name in names {
        push_class(node, &name, node, ctx);
    }
}

/// Записать имена, которые объявление даёт записи с телом, и вернуть первое.
///
/// Указатели и массивы (`*ИмяPtr`, `Имя[1]`) записываются, только когда другого имени
/// у типа нет.
fn push_type_names(
    node: tree_sitter::Node,
    record: tree_sitter::Node,
    ctx: &mut VisitContext,
) -> Option<String> {
    let source = ctx.source;
    let tag = record
        .child_by_field_name("name")
        .map(|n| node_text(n, source));
    let field = match node.kind() {
        "alias_declaration" => "name",
        _ => "declarator",
    };
    let mut cursor = node.walk();
    let declarators: Vec<_> = node.children_by_field_name(field, &mut cursor).collect();
    let mut names: Vec<String> = declarators
        .iter()
        .filter(|n| n.kind() == "type_identifier")
        .map(|n| node_text(*n, source).to_string())
        .filter(|name| Some(name.as_str()) != tag)
        .collect();
    if names.is_empty() && tag.is_none() {
        names.extend(
            declarators
                .first()
                .and_then(|n| declarator_name(*n, source, 0)),
        );
    }
    for name in &names {
        push_class(node, name, record, ctx);
    }
    names.into_iter().next()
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

/// Макросы, которые грамматика принимает за имена, закрыты пробелами: разбор теряет из-за
/// них класс или называет функцию именем макроса. Смещения и номера строк не меняются.
/// - `FMT_BEGIN_NAMESPACE`, `G_END_DECLS` на своей строке;
/// - `class EXPORT Имя {`;
/// - `void f() LOCKS_EXCLUDED(mu_) {`.
///
/// Без таких макросов в тексте — `None`.
fn without_macros(text: &[u8]) -> Option<Vec<u8>> {
    static SCOPE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(r"(?m)^[ \t]*([A-Z0-9_]*_(?:BEGIN|END)(?:_[A-Z0-9_]*)?)[ \t]*(?:/[/*].*)?\r?$")
    });
    // У `struct` имя макроса обязано иметь `_`: `struct POINT p {1, 2};` — переменная.
    static RECORD: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"\b(?:class((?:[ \t]+[A-Z][A-Z0-9_]*)+)|struct((?:[ \t]+[A-Z][A-Z0-9]*_[A-Z0-9_]*)+))[ \t]+([A-Za-z_]\w*)(?:[ \t]+final)?\s*(?:\{|:[^:])",
        )
    });
    static TAIL: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"\)((?:\s|&|(?:const|volatile|override|final|noexcept)\b|[A-Z][A-Z0-9_]*\b(?:[ \t]*\([^(){};]*\))?)+)\{",
        )
    });
    static MACRO: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"\b[A-Z][A-Z0-9_]*\b(?:[ \t]*\([^(){};]*\))?"));

    let mut hidden = Vec::new();
    for found in SCOPE.captures_iter(text) {
        let name = found.get(1).expect("группа обязательна").range();
        if !continues_directive(text, name.start) {
            hidden.push(name);
        }
    }
    for found in RECORD.captures_iter(text) {
        let Some(macros) = found.get(1).or(found.get(2)) else {
            continue;
        };
        let mut range = macros.range();
        // `class API URL final {`: класс называется `URL`.
        if &found[3] == b"final" {
            let name = macros.as_bytes().iter().rposition(|c| b" \t".contains(c));
            range.end = range.start + name.unwrap_or(0);
        }
        hidden.push(range);
    }
    for found in TAIL.captures_iter(text) {
        let tail = found.get(1).expect("группа обязательна");
        let mut macros = MACRO.find_iter(tail.as_bytes()).peekable();
        // После пустой строки идёт другое объявление: `mq_gen(…)`, ниже `TEST_BEGIN(имя) {`.
        let near = macros.peek().is_some_and(|m| {
            let before = &tail.as_bytes()[..m.start()];
            before.iter().filter(|c| **c == b'\n').count() < 2
        });
        if near && follows_function_name(text, tail.start()) {
            hidden.extend(macros.map(|m| tail.start() + m.start()..tail.start() + m.end()));
        }
    }
    let first = (!hidden.is_empty()).then(|| blanked(text, hidden));
    let seen = first.as_deref().unwrap_or(text);
    let lines = macro_lines(seen);
    if lines.is_empty() {
        return first;
    }
    Some(blanked(seen, lines))
}

/// Текст, в котором эти места закрыты пробелами, а переводы строк остались.
fn blanked(text: &[u8], hidden: Vec<Range<usize>>) -> Vec<u8> {
    let mut text = text.to_vec();
    for range in hidden {
        for byte in &mut text[range] {
            if !matches!(byte, b'\r' | b'\n') {
                *byte = b' ';
            }
        }
    }
    text
}

/// Макросы в начале строки, которые грамматика приклеивает к следующему объявлению:
/// - `DIAGNOSTIC_POP` и пустая строка после него: иначе `TEST_BEGIN(имя) {` ниже
///   становится функцией `TEST_BEGIN`;
/// - `DISABLE_WARNING(4275)` перед `class Имя {` и перед `public:`;
/// - `LIB_EXPORT` перед строкой, которая начинает объявление: `template <…>`, `class`;
/// - `ATTR_USED` перед конструктором класса из этого же файла, и на одной строке с ним.
///
/// Условие `requires(…)` под `#if` между заголовком и телом функции и пометка у параметра, `f(T&& value LIFETIME_BOUND) {`: с ней грамматика теряет
/// тело функции.
fn macro_lines(text: &[u8]) -> Vec<Range<usize>> {
    static ALONE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(r"(?m)^[ \t]*([A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+)[ \t]*\r?\n[ \t]*\r?$")
    });
    static CALL: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?m)^[ \t]*([A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+[ \t]*\([^(){};]*\))[ \t]*\r?\n(?:\s*(?:class|struct)[ \t]+[A-Za-z_][\w \t]*(?:\{|:[^:])|[ \t]*(?:public|private|protected)[ \t]*:)",
        )
    });
    static BEFORE_WORD: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?m)^[ \t]*([A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+)[ \t]*\r?\n[ \t]*(?:template|class|struct|enum|union|namespace|using|typedef|static|extern|inline|constexpr|explicit|virtual)\b",
        )
    });
    static BEFORE_NAME: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?m)^[ \t]*([A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+)(?:[ \t]*\r?\n[ \t]*|[ \t]+)(?:explicit[ \t]+)?([A-Za-z_]\w*)[ \t]*\(",
        )
    });
    static RECORD: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"\b(?:class|struct)[ \t]+(?:[A-Z][A-Z0-9_]*[ \t]+)?([A-Za-z_]\w*)(?:[ \t]+final)?\s*(?:\{|:[^:])",
        )
    });

    static REQUIRES: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"\)[ \t]*\r?\n?((?:[ \t]*[A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+[ \t]*\r?\n)?[ \t]*#[ \t]*if[^\n]*\n[ \t]*requires[ \t]*\([^\n;{}]*\)[ \t]*\r?\n[ \t]*#[ \t]*endif[^\n]*\n)\s*\{",
        )
    });
    static PARAMETER: LazyLock<Regex> = LazyLock::new(|| {
        pattern(r"[\w>&*][\s&*]+([a-z_]\w*)[ \t]+([A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+)\s*[,)]")
    });
    // После этих слов прописными записан тип или имя: `(const FOO_T)`, `(int FOO_BAR)`.
    const NOT_A_NAME: [&str; 23] = [
        "const", "volatile", "struct", "class", "enum", "union", "typename", "sizeof", "return",
        "case", "new", "register", "unsigned", "signed", "int", "long", "short", "char", "bool",
        "float", "double", "void", "auto",
    ];

    let group = |found: &Captures, n: usize| found.get(n).expect("группа обязательна").range();
    let before_declaration = CALL
        .captures_iter(text)
        .chain(BEFORE_WORD.captures_iter(text))
        .chain(REQUIRES.captures_iter(text));
    let mut hidden: Vec<_> = before_declaration.map(|c| group(&c, 1)).collect();
    let mut records: Option<HashSet<&[u8]>> = None;
    for found in BEFORE_NAME.captures_iter(text) {
        let records = records.get_or_insert_with(|| {
            let names = RECORD.captures_iter(text);
            names.map(|c| &text[group(&c, 1)]).collect()
        });
        if records.contains(&text[group(&found, 2)]) {
            hidden.push(group(&found, 1));
        }
    }
    for found in ALONE.captures_iter(text) {
        let name = group(&found, 1);
        if ends_declaration(&text[..name.start]) {
            hidden.push(name);
        }
    }
    for found in PARAMETER.captures_iter(text) {
        let word = &text[group(&found, 1)];
        if !NOT_A_NAME.iter().any(|other| word == other.as_bytes()) {
            hidden.push(group(&found, 2));
        }
    }
    hidden.retain(|range| !continues_directive(text, range.start));
    hidden
}

/// Продолжает ли строка с этим местом директиву: предыдущая кончается на `\`.
fn continues_directive(text: &[u8], at: usize) -> bool {
    let line = text[..at].iter().rposition(|c| *c == b'\n').unwrap_or(0);
    text[..line].trim_ascii_end().ends_with(b"\\")
}

/// Закончено ли на этом месте предыдущее объявление: иначе имя на своей строке —
/// продолжение перечисления или выражения.
fn ends_declaration(before: &[u8]) -> bool {
    let before = before.trim_ascii_end();
    let line = before.rsplit(|c| *c == b'\n').next().unwrap_or(before);
    let line = line.trim_ascii_start();
    before.is_empty()
        || before.ends_with(b";")
        || before.ends_with(b"}")
        || before.ends_with(b"*/")
        || line.starts_with(b"#")
        || line.starts_with(b"//")
}

/// Имена макросов латинские, поэтому классы `\w`, `\s` и `\b` здесь без Юникода.
fn pattern(text: &str) -> Regex {
    let mut builder = RegexBuilder::new(text);
    let built = builder.unicode(false).build();
    built.expect("выражение постоянно и верно")
}

/// Стоит ли перед скобками, которые закрылись на `end`, имя функции. Перед
/// `if (a) FOR_EACH(i) {` стоит условие, и макрос в нём — вызов, а в
/// `struct alignas(8) FOO {` прописными буквами записано имя структуры. Скобки в `#if` и
/// в комментарии к макросу строкой ниже не относятся.
fn follows_function_name(text: &[u8], end: usize) -> bool {
    const OTHER: [&str; 15] = [
        "if",
        "for",
        "while",
        "switch",
        "catch",
        "constexpr",
        "noexcept",
        "new",
        "return",
        "explicit",
        "requires",
        "alignas",
        "decltype",
        "__attribute__",
        "__declspec",
    ];
    let mut open = 0;
    let start = text[..end].iter().rposition(|c| {
        open += i32::from(*c == b')') - i32::from(*c == b'(');
        open == 0
    });
    let before = text[..start.unwrap_or(0)].trim_ascii_end();
    let name = before
        .iter()
        .rposition(|c| !c.is_ascii_alphanumeric() && *c != b'_')
        .map_or(0, |at| at + 1);
    let (before, word) = before.split_at(name);
    let line = before.rsplit(|c| *c == b'\n').next().unwrap_or(before);
    // Слово целиком прописными — сам макрос: `DEPRECATED("…") FOO() {`.
    word.iter().any(u8::is_ascii_lowercase)
        && !OTHER.iter().any(|other| word == other.as_bytes())
        && !line.trim_ascii_start().starts_with(b"#")
        && !line.windows(2).any(|pair| pair == b"//")
}

/// Общая точка входа для C и C++ (`is_cpp` выбирает грамматику).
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

    let text = without_directive_tails(source);
    let text = without_macros(&text).map_or(text, Cow::Owned);
    let tree = ts_parser
        .parse(text, None)
        .ok_or_else(|| anyhow!("tree-sitter не смог распарсить файл"))?;

    let root = tree.root_node();
    let source_bytes = source.as_bytes();
    let lines_total = source.lines().count();

    let mut ctx = VisitContext::new(source_bytes);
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

    /// После пустой строки макрос начинает своё объявление, а не дополняет предыдущее.
    #[test]
    fn test_parse_c_macro_after_an_empty_line() {
        let source = "mq_gen(mq_, mq_t)\n\nTEST_BEGIN(basic) {\n    run();\n}\n";
        let result = CParser::new().parse(source, "test.c").unwrap();
        let names: Vec<_> = result.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["basic"]);
    }

    /// Макрос один на строке не забирает имя у следующей функции (jemalloc).
    #[test]
    fn test_parse_c_macro_on_its_own_line() {
        let source = "TEST_BEGIN(first) {\n    one();\n}\nTEST_END\n\n/* снова включить */\nDIAGNOSTIC_POP\n\nTEST_BEGIN(second) {\n    two();\n}\nTEST_END\n\nint limits[] = {\n    LOW_LIMIT,\n    HIGH_LIMIT\n\n};\n";
        let result = CParser::new().parse(source, "test.c").unwrap();
        let names: Vec<_> = result
            .functions
            .iter()
            .map(|f| (f.name.as_str(), f.line_start))
            .collect();
        assert_eq!(names, [("first", 1), ("second", 9)]);
        let calls: Vec<_> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        assert_eq!(calls, [("first", "one"), ("second", "two")]);
        assert_eq!(
            without_macros(b"int limits[] = {\n    HIGH_LIMIT\n\n};\n"),
            None
        );
        // Продолжение `#define` остаётся на месте, иначе он забирает строку ниже.
        for text in [
            "#define MMAP \\\n\tDO_IOCTL(a, b)\n\nstruct mmap_args {\n\tint a;\n};\n",
            "#define LAST \\\n\tLIST_END\nstruct list {\n\tint a;\n};\n",
            "#define MASK \\\n\tFLAG_ONE\n\nstruct mask {\n\tint a;\n};\n",
        ] {
            assert_eq!(without_macros(text.as_bytes()), None, "{text}");
            let result = CParser::new().parse(text, "test.h").unwrap();
            assert_eq!(result.classes.len(), 1, "{text}");
        }
        for text in [
            "int f(const FOO_T);\n",
            "int f(unsigned A_B, struct C_D);\n",
        ] {
            assert_eq!(without_macros(text.as_bytes()), None, "{text}");
        }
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
                ["Kind", "Later", "Named", "Number", "Point", "Same", "Tag", "Value"]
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

    /// Имя, которое есть только у указателя или массива, — единственное имя типа.
    /// Вложенные записи видны в обоих языках.
    #[test]
    fn test_parse_c_typedef_without_plain_name() {
        let source = "typedef struct { int a; } *Handle;\n\
                      typedef struct { int a; } Buf[1];\n\
                      typedef struct Tg { int c; } *TgPtr;\n\
                      typedef struct { struct In { int z; } i; } Out;\n\
                      struct Outer { struct Deep { int z; } d; };\n\
                      typedef struct { int a; } A1, A2;\n\
                      typedef const struct { int q; } Cq;\n\
                      struct { struct Held { int q; } h; } variable;\n";
        for is_cpp in [false, true] {
            let parsed = parse_c(source, is_cpp).unwrap();
            let mut names: Vec<&str> = parsed.classes.iter().map(|c| c.name.as_str()).collect();
            names.sort();
            assert_eq!(
                names,
                ["A1", "A2", "Buf", "Cq", "Deep", "Handle", "Held", "In", "Out", "Outer", "Tg"],
                "{is_cpp}"
            );
        }
    }

    /// `using Имя = struct {…};` объявляет тип так же, как `typedef`.
    #[test]
    fn test_parse_cpp_using_record() {
        let source = "using U1 = struct { int m() { return g1(); } };\n\
                      using U2 = enum { Z1 };\n\
                      using U3 = struct Nm { int n() { return g2(); } };\n\
                      using U4 = std::vector<int>;\n\
                      class Holder { typedef struct { int hv() { return g3(); } } Inner; };\n\
                      struct { int lone() { return g4(); } } variable;\n";
        let parsed = parse_c(source, true).unwrap();
        let mut names: Vec<&str> = parsed.classes.iter().map(|c| c.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["Holder", "Inner", "Nm", "U1", "U2", "U3", "U4"]);
        let functions: Vec<_> = parsed
            .functions
            .iter()
            .map(|f| f.qualified_name.as_deref().unwrap_or(&f.name))
            .collect();
        assert_eq!(functions, ["U1::m", "Nm::n", "Inner::hv", "lone"]);
        assert_eq!(parsed.calls.len(), 4);
    }
}
