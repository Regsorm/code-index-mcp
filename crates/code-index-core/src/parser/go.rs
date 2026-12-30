use anyhow::{anyhow, Result};

use super::callee::callee_name;
use super::types::too_deep;
use super::types::{
    sha256_hex, ParseResult, ParsedCall, ParsedClass, ParsedFunction, ParsedImport, ParsedVariable,
    PARSE_TIMEOUT_MS,
};
use super::LanguageParser;

/// Парсер Go-файлов на основе tree-sitter
pub struct GoParser;

impl Default for GoParser {
    fn default() -> Self {
        Self::new()
    }
}

impl GoParser {
    pub fn new() -> Self {
        GoParser
    }
}

impl LanguageParser for GoParser {
    fn language_name(&self) -> &str {
        "go"
    }

    fn file_extensions(&self) -> &[&str] {
        &["go"]
    }

    fn parse(&self, source: &str, _file_path: &str) -> Result<ParseResult> {
        parse_go(source)
    }
}

/// Получить текст узла AST из байтового среза
fn node_text<'a>(node: tree_sitter::Node<'a>, source: &'a [u8]) -> &'a str {
    node.utf8_text(source).unwrap_or("")
}

/// Извлечь комментарий-документацию перед объявлением.
/// В Go это подряд идущие узлы `comment` (и `//`, и `/* */`) непосредственно
/// над объявлением — штатный способ документирования, эквивалент docstring.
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

/// Найти первый дочерний узел с заданным kind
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

/// Контекст обхода AST Go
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

/// Рекурсивный обход AST Go.
/// - `current_func` — имя ближайшей функции-контейнера для вызовов
/// - `top_level` — находимся ли мы на уровне пакета
fn visit_node(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    current_func: Option<&str>,
    top_level: bool,
    depth: usize,
) {
    // Ограничение глубины для защиты от переполнения стека
    if too_deep(depth) {
        return;
    }

    match node.kind() {
        "function_declaration" => {
            visit_function_decl(node, ctx, current_func, depth);
        }
        "method_declaration" => {
            visit_method_decl(node, ctx, current_func, depth);
        }
        "type_declaration" => {
            visit_type_decl(node, ctx);
        }
        "import_declaration" => {
            visit_import_decl(node, ctx);
        }
        "var_declaration" | "const_declaration" if top_level => {
            visit_var_or_const_decl(node, ctx);
            // Значение переменной пакета тоже вызывает: `var cfg = load()`.
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, current_func, false, depth + 1);
            }
        }
        "call_expression" | "type_conversion_expression" => {
            if node.kind() == "call_expression" {
                visit_call_expr(node, ctx, current_func);
            } else {
                visit_generic_call(node, ctx, current_func);
            }
            // Обходим ВСЕХ детей: вложенный вызов бывает и в получателе
            // цепочки (`f(x).Method()`), не только в аргументах.
            let mut cur = node.walk();
            for child in node.children(&mut cur) {
                visit_node(child, ctx, current_func, false, depth + 1);
            }
        }
        _ => {
            // Для остальных узлов — рекурсивный обход дочерних
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                // На верхнем уровне оставляем top_level=true для прямых детей source_file
                visit_node(
                    child,
                    ctx,
                    current_func,
                    top_level && node.kind() == "source_file",
                    depth + 1,
                );
            }
        }
    }
}

/// Обработать function_declaration → functions
fn visit_function_decl(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    _parent_func: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;

    // Имя функции: поле name (identifier)
    let name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if name.is_empty() {
        return;
    }

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    // Параметры функции: поле parameters
    let args = node
        .child_by_field_name("parameters")
        .map(|n| node_text(n, source).to_string());

    // Тип возвращаемого значения: поле result
    let return_type = node
        .child_by_field_name("result")
        .map(|n| node_text(n, source).to_string());

    let body_text = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body_text);
    let docstring = extract_doc(node, source);

    let func_name = name.clone();
    ctx.functions.push(ParsedFunction {
        name,
        qualified_name: None, // Обычная функция — нет qualified_name
        line_start,
        line_end,
        args,
        return_type,
        docstring,
        body: body_text,
        is_async: false, // В Go нет async keyword
        node_hash,
        ..Default::default()
    });

    // Рекурсивно обходим тело функции для поиска вызовов
    if let Some(body_node) = node.child_by_field_name("body") {
        let mut cursor = body_node.walk();
        for child in body_node.children(&mut cursor) {
            visit_node(child, ctx, Some(&func_name), false, depth + 1);
        }
    }
}

/// Обработать method_declaration → functions с qualified_name ReceiverType.method
fn visit_method_decl(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    _parent_func: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;

    // Имя метода: поле name (field_identifier или identifier)
    let name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if name.is_empty() {
        return;
    }

    // Тип получателя: поле receiver содержит parameter_list вида (s *Server)
    // Нужно найти тип внутри: убираем *, берём type_identifier
    let receiver_type = extract_receiver_type(node, source);

    let qualified_name = receiver_type.as_deref().map(|r| format!("{}.{}", r, name));

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    // Параметры метода: поле parameters
    let args = node
        .child_by_field_name("parameters")
        .map(|n| node_text(n, source).to_string());

    // Тип возвращаемого значения: поле result
    let return_type = node
        .child_by_field_name("result")
        .map(|n| node_text(n, source).to_string());

    let body_text = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body_text);
    let docstring = extract_doc(node, source);

    let func_name = name.clone();
    ctx.functions.push(ParsedFunction {
        name,
        qualified_name,
        line_start,
        line_end,
        args,
        return_type,
        docstring,
        body: body_text,
        is_async: false,
        node_hash,
        ..Default::default()
    });

    // Рекурсивно обходим тело для вызовов
    if let Some(body_node) = node.child_by_field_name("body") {
        let mut cursor = body_node.walk();
        for child in body_node.children(&mut cursor) {
            visit_node(child, ctx, Some(&func_name), false, depth + 1);
        }
    }
}

/// Извлечь имя типа получателя из поля receiver метода.
/// Пример: `(s *Server)` → "Server", `(h Handler)` → "Handler", `(s *Set[K])` → "Set"
fn extract_receiver_type(method_node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    // Поле receiver — это parameter_list: (s *Server) или (s Server)
    let receiver = method_node.child_by_field_name("receiver")?;

    // Внутри parameter_list ищем parameter_declaration
    let param_decl = find_child_by_kind(receiver, "parameter_declaration")?;

    // В parameter_declaration тип может быть:
    // - pointer_type → type_identifier (для *Server)
    // - type_identifier (для Server)
    let type_node = param_decl.child_by_field_name("type").or_else(|| {
        // Если поле "type" не найдено — ищем среди дочерних
        let mut cursor = param_decl.walk();
        let found = param_decl.children(&mut cursor).find(|c| {
            matches!(
                c.kind(),
                "type_identifier" | "pointer_type" | "qualified_type" | "generic_type"
            )
        });
        found
    })?;

    let mut named = type_node;
    if named.kind() == "pointer_type" {
        named = named.named_child(0)?;
    }
    if named.kind() == "generic_type" {
        named = named.child_by_field_name("type")?;
    }
    Some(node_text(named, source).to_string())
}

/// Обработать type_declaration → classes (struct или interface)
fn visit_type_decl(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;

    // Комментарий стоит перед всем объявлением `type (...)`, а не перед его
    // отдельными спецификациями — берём его один раз и раздаём всем.
    let doc = extract_doc(node, source);

    // type_declaration может содержать несколько type_spec
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if matches!(child.kind(), "type_spec" | "type_alias") {
            visit_type_spec(child, ctx, source, doc.as_deref());
        }
    }
}

/// Обработать type_spec внутри type_declaration
fn visit_type_spec(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    source: &[u8],
    doc: Option<&str>,
) {
    // Имя типа: поле name (type_identifier)
    let name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if name.is_empty() {
        return;
    }

    // Тип: поле type — проверяем struct_type или interface_type
    let type_node = match node.child_by_field_name("type") {
        Some(n) => n,
        None => return,
    };

    let bases = match type_node.kind() {
        "struct_type" => None,
        "interface_type" => Some("interface".to_string()),
        // `type UserID int`, `type Handler func(…) error`, `type Old = New`
        _ => Some(node_text(type_node, source).chars().take(200).collect()),
    };

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    let body_text = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body_text);

    ctx.classes.push(ParsedClass {
        name,
        line_start,
        line_end,
        bases,
        docstring: doc.map(|s| s.to_string()),
        body: body_text,
        node_hash,
    });
}

/// Обработать import_declaration → imports
fn visit_import_decl(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    // import_declaration содержит либо один import_spec, либо import_spec_list
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "import_spec" => {
                collect_import_spec(child, source, line, ctx);
            }
            "import_spec_list" => {
                let mut list_cursor = child.walk();
                for spec in child.children(&mut list_cursor) {
                    if spec.kind() == "import_spec" {
                        collect_import_spec(spec, source, spec.start_position().row + 1, ctx);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Разобрать import_spec: [alias] "path"
fn collect_import_spec(
    node: tree_sitter::Node,
    source: &[u8],
    line: usize,
    ctx: &mut VisitContext,
) {
    // Путь пакета: поле path (interpreted_string_literal), снимаем кавычки
    let path_raw = node
        .child_by_field_name("path")
        .map(|n| node_text(n, source))
        .unwrap_or("");

    // Убираем обрамляющие кавычки: "..." или `...`
    let path = path_raw.trim_matches(['"', '`']).to_string();
    if path.is_empty() {
        return;
    }

    // Псевдоним: поле name (identifier или ".")
    let alias = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
        .filter(|s| !s.is_empty());

    // Модуль — весь путь, name — последний сегмент (базовое имя пакета)
    let (module, pkg_name) = if let Some(pos) = path.rfind('/') {
        (Some(path[..pos].to_string()), path[pos + 1..].to_string())
    } else {
        (None, path.clone())
    };

    ctx.imports.push(ParsedImport {
        module,
        name: Some(pkg_name),
        alias,
        line,
        kind: "import".to_string(),
    });
}

/// Обработать var_declaration или const_declaration на уровне пакета → variables
fn visit_var_or_const_decl(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;

    // var_declaration содержит var_spec; const_declaration содержит const_spec
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "var_spec" | "const_spec" => collect_var_spec(child, source, ctx),
            // `var ( a = 1; b = 2 )`
            "var_spec_list" => {
                let mut list = child.walk();
                for spec in child.children(&mut list) {
                    if spec.kind() == "var_spec" {
                        collect_var_spec(spec, source, ctx);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Собрать переменные из var_spec или const_spec
fn collect_var_spec(node: tree_sitter::Node, source: &[u8], ctx: &mut VisitContext) {
    let line = node.start_position().row + 1;

    // `x, y = 1, 2`: у каждого имени своё поле name.
    let mut cursor = node.walk();
    let names: Vec<String> = node
        .children_by_field_name("name", &mut cursor)
        .filter(|n| n.kind() == "identifier")
        .map(|n| node_text(n, source).to_string())
        .collect();

    // Значение: поле value (expression_list или одно выражение)
    let value = node.child_by_field_name("value").map(|n| {
        let text = node_text(n, source);
        if text.chars().count() > 200 {
            text.chars().take(200).collect()
        } else {
            text.to_string()
        }
    });

    for name in names {
        if !name.is_empty() {
            ctx.variables.push(ParsedVariable {
                name,
                value: value.clone(),
                line,
            });
        }
    }
}

/// Обобщённый вызов с одним аргументом, `Load[int](1)`: грамматика отдаёт его как
/// преобразование типа. Так же записан вызов элемента `handlers[i](1)`, поэтому в
/// скобках должен стоять тип: встроенный, составной, с большой буквы или не один.
fn visit_generic_call(node: tree_sitter::Node, ctx: &mut VisitContext, current_func: Option<&str>) {
    const BUILTIN: &[&str] = &[
        "any",
        "bool",
        "byte",
        "complex64",
        "complex128",
        "error",
        "float32",
        "float64",
        "int",
        "int8",
        "int16",
        "int32",
        "int64",
        "rune",
        "string",
        "uint",
        "uint8",
        "uint16",
        "uint32",
        "uint64",
        "uintptr",
    ];
    let source = ctx.source;
    let generic = node
        .child_by_field_name("type")
        .filter(|n| n.kind() == "generic_type");
    let Some((function, types)) = generic.and_then(|n| {
        Some((
            n.child_by_field_name("type")?,
            n.child_by_field_name("type_arguments")?,
        ))
    }) else {
        return;
    };
    let is_type = |elem: tree_sitter::Node| {
        let Some(inner) = elem.named_child(0) else {
            return false;
        };
        let name = inner.child_by_field_name("name").unwrap_or(inner);
        let text = node_text(name, source);
        name.kind() != "type_identifier"
            || BUILTIN.contains(&text)
            || text.starts_with(char::is_uppercase)
    };
    if types.named_child_count() < 2 && !types.named_child(0).is_some_and(is_type) {
        return;
    }
    let name = function.child_by_field_name("name").unwrap_or(function);
    ctx.calls.push(ParsedCall {
        caller: current_func.unwrap_or("<module>").to_string(),
        callee: node_text(name, source).to_string(),
        line: node.start_position().row + 1,
    });
}

/// Обработать call_expression → calls
fn visit_call_expr(node: tree_sitter::Node, ctx: &mut VisitContext, current_func: Option<&str>) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    // В Go call_expression: поле function — выражение-функция (`pkg.Func` → `Func`)
    let callee = match node
        .child_by_field_name("function")
        .and_then(|n| callee_name(n, source))
    {
        Some(name) => name,
        None => return,
    };

    let caller = current_func.unwrap_or("<module>").to_string();
    ctx.calls.push(ParsedCall {
        caller,
        callee,
        line,
    });
}

/// Главная функция парсинга Go-файла
fn parse_go(source: &str) -> Result<ParseResult> {
    let mut ts_parser = tree_sitter::Parser::new();
    ts_parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .map_err(|e| anyhow!("Ошибка установки языка tree-sitter-go: {}", e))?;

    // Дедлайн разбора — страховка от нелинейной деградации tree-sitter на
    // патологическом вводе (минифицированные и сгенерированные файлы).
    #[allow(deprecated)]
    ts_parser.set_timeout_micros(PARSE_TIMEOUT_MS * 1000);

    let tree = ts_parser
        .parse(source, None)
        .ok_or_else(|| anyhow!("tree-sitter не смог распарсить Go-файл"))?;

    let root = tree.root_node();
    let source_bytes = source.as_bytes();

    // Количество строк
    let lines_total = source.lines().count();

    // Обход AST: обходим прямых потомков source_file
    let mut ctx = VisitContext::new(source_bytes);
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        visit_node(child, &mut ctx, None, true, 0);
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
    fn test_parse_go_function() {
        let parser = GoParser::new();
        let source =
            "package main\n\nfunc hello(name string) string {\n\treturn \"Hello \" + name\n}\n";
        let result = parser.parse(source, "test.go").unwrap();
        assert_eq!(result.functions.len(), 1, "Должна быть одна функция");
        assert_eq!(result.functions[0].name, "hello");
    }

    #[test]
    fn test_parse_go_method() {
        let parser = GoParser::new();
        let source = "package main\n\ntype Server struct {\n\tPort int\n}\n\nfunc (s *Server) Start() error {\n\treturn nil\n}\n";
        let result = parser.parse(source, "test.go").unwrap();

        // Должна быть структура Server
        assert!(
            result.classes.iter().any(|c| c.name == "Server"),
            "Должна быть структура Server"
        );

        // Должен быть метод Start с qualified_name Server.Start
        let method = result.functions.iter().find(|f| f.name == "Start");
        assert!(method.is_some(), "Должен быть метод Start");
        assert_eq!(
            method.unwrap().qualified_name,
            Some("Server.Start".to_string()),
            "qualified_name должен быть Server.Start"
        );
    }

    /// Метод обобщённого типа принадлежит типу без его параметров.
    #[test]
    fn test_parse_go_generic_receiver() {
        let source = "package a\n\ntype Set[K any] struct{}\n\nfunc (s *Set[K]) Add() {}\nfunc (s Set[K]) Len() {}\nfunc (*Pair[K, V]) Swap() {}\n";
        let result = GoParser::new().parse(source, "a.go").unwrap();
        let names: Vec<_> = result
            .functions
            .iter()
            .map(|f| f.qualified_name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(names, ["Set.Add", "Set.Len", "Pair.Swap"]);
    }

    /// P-5: комментарий перед объявлением — штатный способ документирования в Go.
    /// Раньше `docstring` у Go был пуст всегда, независимо от наличия комментария.
    #[test]
    fn test_parse_go_doc_comment() {
        let parser = GoParser::new();
        let source = "package main\n\n\
// Start запускает сервер.\n\
// Вторая строка комментария.\n\
func Start() {}\n\n\
// Handler обрабатывает запросы.\n\
type Handler interface {\n\tHandle()\n}\n";
        let result = parser.parse(source, "test.go").unwrap();

        let f = result
            .functions
            .iter()
            .find(|f| f.name == "Start")
            .unwrap_or_else(|| panic!("функция Start не найдена: {:?}", result.functions));
        let doc = f.docstring.as_deref().unwrap_or("");
        assert!(
            doc.contains("Start запускает сервер"),
            "комментарий функции не извлечён: {:?}",
            f.docstring
        );
        assert!(
            doc.contains("Вторая строка"),
            "собраны не все строки комментария: {:?}",
            f.docstring
        );

        let t = result
            .classes
            .iter()
            .find(|c| c.name == "Handler")
            .unwrap_or_else(|| panic!("тип Handler не найден: {:?}", result.classes));
        assert!(
            t.docstring
                .as_deref()
                .unwrap_or("")
                .contains("Handler обрабатывает"),
            "комментарий типа не извлечён: {:?}",
            t.docstring
        );
    }

    #[test]
    fn test_parse_go_interface() {
        let parser = GoParser::new();
        let source =
            "package main\n\ntype Handler interface {\n\tHandle(req Request) Response\n}\n";
        let result = parser.parse(source, "test.go").unwrap();

        let iface = result.classes.iter().find(|c| c.name == "Handler");
        assert!(iface.is_some(), "Должен быть интерфейс Handler");
        assert_eq!(
            iface.unwrap().bases,
            Some("interface".to_string()),
            "bases должен быть \"interface\""
        );
    }

    #[test]
    fn test_parse_go_imports() {
        let parser = GoParser::new();
        let source = "package main\n\nimport (\n\t\"fmt\"\n\t\"os\"\n\tlog \"github.com/sirupsen/logrus\"\n)\n";
        let result = parser.parse(source, "test.go").unwrap();
        assert!(
            result.imports.len() >= 3,
            "Должно быть минимум 3 импорта, найдено: {}",
            result.imports.len()
        );
    }

    #[test]
    fn test_parse_go_const_var() {
        let parser = GoParser::new();
        let source = "package main\n\nconst MaxRetries = 3\nvar Debug = false\n";
        let result = parser.parse(source, "test.go").unwrap();
        assert!(
            result.variables.len() >= 2,
            "Должно быть минимум 2 переменные, найдено: {}",
            result.variables.len()
        );
    }

    #[test]
    fn test_parse_go_calls() {
        let parser = GoParser::new();
        let source = "package main\n\nfunc main() {\n\tfmt.Println(\"hello\")\n\tprocess()\n}\n";
        let result = parser.parse(source, "test.go").unwrap();
        assert!(
            result.calls.len() >= 2,
            "Должно быть минимум 2 вызова, найдено: {}",
            result.calls.len()
        );
        let names: Vec<&str> = result.calls.iter().map(|c| c.callee.as_str()).collect();
        // Селектор пакета в имя не идёт: ищем `Println`, а не `fmt.Println`.
        assert!(names.contains(&"Println"), "callee: {names:?}");
        assert!(names.contains(&"process"), "callee: {names:?}");
    }

    /// Вызовы справа от `:=`, в условии `if`, в теле функции-значения и в
    /// значении переменной пакета попадают в граф, а сами локальные
    /// переменные — нет.
    #[test]
    fn test_parse_go_calls_in_declarations() {
        let parser = GoParser::new();
        let source = "package main\n\nvar top = inVar()\n\nvar (\n\tgrouped = inGroup()\n)\n\nfunc main() {\n\tx := inShort()\n\tif err := inIf(); err != nil {\n\t\t_ = x\n\t}\n\tf := func() {\n\t\tvar inner = inClosure()\n\t\t_ = inner\n\t}\n\tf()\n}\n";
        let result = parser.parse(source, "test.go").unwrap();
        let calls: Vec<(&str, &str)> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        // Равенство, а не вхождение: ни один вызов не записан дважды.
        assert_eq!(
            calls,
            [
                ("<module>", "inVar"),
                ("<module>", "inGroup"),
                ("main", "inShort"),
                ("main", "inIf"),
                ("main", "inClosure"),
                ("main", "f"),
            ]
        );
        for local in ["x", "err", "f", "inner"] {
            assert!(
                !result.variables.iter().any(|v| v.name == local),
                "локальная переменная {local} попала в индекс: {:?}",
                result.variables
            );
        }
    }

    /// Путь пакета в обратных кавычках — такой же, как в двойных.
    #[test]
    fn test_parse_go_raw_import_path() {
        let imports: Vec<_> = GoParser::new()
            .parse("package a\nimport (\n\tr `raw/path`\n\t\"fmt\"\n)\n", "a")
            .unwrap()
            .imports
            .iter()
            .map(|i| {
                let text = |v: &Option<String>| v.clone().unwrap_or_default();
                (text(&i.module), text(&i.name), text(&i.alias))
            })
            .collect();
        let expected = [("raw", "path", "r"), ("", "fmt", "")];
        let expected: Vec<_> = expected
            .iter()
            .map(|(m, n, a)| (m.to_string(), n.to_string(), a.to_string()))
            .collect();
        assert_eq!(imports, expected);
    }

    /// `type R = struct {…}` объявляет тип так же, как `type R struct {…}`.
    #[test]
    fn test_parse_go_struct_alias() {
        let parsed = GoParser::new()
            .parse(
                "package a\ntype R = struct{ c int }\ntype S = string\n",
                "a.go",
            )
            .unwrap();
        let names: Vec<_> = parsed.classes.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["R", "S"]);
    }
}
