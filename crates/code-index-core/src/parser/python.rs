use anyhow::{anyhow, Result};

use super::callee::callee_name;
use super::types::too_deep;
use super::types::{
    sha256_hex, ParseResult, ParsedCall, ParsedClass, ParsedFunction, ParsedImport, ParsedVariable,
    PARSE_TIMEOUT_MS,
};
use super::LanguageParser;

/// Парсер Python-файлов на основе tree-sitter
pub struct PythonParser;

impl Default for PythonParser {
    fn default() -> Self {
        Self::new()
    }
}

impl PythonParser {
    pub fn new() -> Self {
        PythonParser
    }
}

impl LanguageParser for PythonParser {
    fn language_name(&self) -> &str {
        "python"
    }

    fn file_extensions(&self) -> &[&str] {
        &["py"]
    }

    fn parse(&self, source: &str, _file_path: &str) -> Result<ParseResult> {
        parse_python(source)
    }
}

/// Получить текст узла AST из байтового среза
fn node_text<'a>(node: tree_sitter::Node<'a>, source: &'a [u8]) -> &'a str {
    node.utf8_text(source).unwrap_or("")
}

/// Извлечь docstring из тела функции или класса.
/// Ищет первый expression_statement в блоке body, содержащий строковой литерал.
fn extract_docstring(body_node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let mut cursor = body_node.walk();
    // Смотрим только первый значимый узел body (docstring всегда первый).
    let first = body_node.children(&mut cursor).next()?;
    if first.kind() == "expression_statement" {
        // Первый дочерний элемент expression_statement
        if let Some(expr) = first.child(0) {
            let kind = expr.kind();
            if kind == "string" || kind == "concatenated_string" {
                return Some(node_text(expr, source).to_string());
            }
        }
    }
    None
}

/// Контекст обхода AST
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

/// Рекурсивный обход узла AST.
/// - `node` — текущий узел
/// - `ctx` — контекст сбора данных
/// - `class_name` — имя класса-контейнера (если функция является методом)
/// - `current_func` — имя ближайшей функции-контейнера (для определения caller у вызовов)
/// - `parent_kind` — kind родительского узла
fn visit_node(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    parent_kind: &str,
    depth: usize,
) {
    // Предел глубины обхода — защита от переполнения стека (P-2)
    if too_deep(depth) {
        return;
    }

    match node.kind() {
        "function_definition" => {
            visit_function(node, ctx, class_name, current_func, parent_kind, depth);
        }
        "decorated_definition" => {
            // Декорированное определение может содержать async function_definition
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "function_definition" {
                    visit_function(child, ctx, class_name, current_func, node.kind(), depth);
                } else if child.kind() == "class_definition" {
                    visit_class(child, ctx, current_func, depth);
                } else {
                    // Рекурсивно обходим остальные дочерние узлы (например, декораторы)
                    visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
                }
            }
        }
        "class_definition" => {
            visit_class(node, ctx, current_func, depth);
        }
        "import_statement" => {
            visit_import(node, ctx, false);
        }
        "import_from_statement" | "future_import_statement" => {
            visit_import(node, ctx, true);
        }
        "call" => {
            visit_call(node, ctx, current_func);
            // Обходим ВСЕХ детей: вложенные вызовы бывают не только в
            // аргументах, но и в получателе цепочки — `json.dumps(x).encode()`
            // прячет вызов `dumps` внутри узла-функции внешнего вызова.
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
            }
        }
        "expression_statement" => {
            // Переменные на уровне модуля: parent == "module"
            if parent_kind == "module" {
                if let Some(assign) = find_child_by_kind(node, "assignment") {
                    visit_assignment(assign, ctx);
                } else if let Some(assign) = find_child_by_kind(node, "augmented_assignment") {
                    // Пропускаем += -= и т.д.
                    let _ = assign;
                }
            }
            // В любом случае рекурсивно обходим дочерние узлы для поиска вызовов
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
            }
        }
        "assignment" => {
            // Переменные на уровне модуля
            if parent_kind == "module" {
                visit_assignment(node, ctx);
            }
            // Рекурсивно обходим правую часть для вызовов
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
            }
        }
        "type_alias_statement" => {
            visit_type_alias(node, ctx, current_func);
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
            }
        }
        _ => {
            // `if`, `try` и `with` на уровне модуля своей области видимости не создают.
            let transparent = parent_kind == "module"
                && matches!(
                    node.kind(),
                    "if_statement"
                        | "elif_clause"
                        | "else_clause"
                        | "try_statement"
                        | "except_clause"
                        | "finally_clause"
                        | "with_statement"
                        | "block"
                );
            let kind = if transparent { "module" } else { node.kind() };
            // Рекурсивно обходим дочерние узлы
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, kind, depth + 1);
            }
        }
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

/// Найти дочерний узел по field name
fn find_child_by_field<'a>(
    node: tree_sitter::Node<'a>,
    field: &str,
) -> Option<tree_sitter::Node<'a>> {
    node.child_by_field_name(field)
}

/// Обработать function_definition
fn visit_function(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    parent_kind: &str,
    depth: usize,
) {
    let source = ctx.source;

    // Имя функции
    let name = find_child_by_field(node, "name")
        .or_else(|| find_child_by_kind(node, "identifier"))
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if name.is_empty() {
        return;
    }

    // Qualified name: "ClassName.func_name" если метод класса
    let qualified_name = class_name.map(|cn| format!("{}.{}", cn, name));

    // Позиция
    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    // Аргументы
    let args = find_child_by_field(node, "parameters")
        .or_else(|| find_child_by_kind(node, "parameters"))
        .map(|n| node_text(n, source).to_string());

    // Тип возвращаемого значения (аннотация после ->)
    let return_type = node
        .child_by_field_name("return_type")
        .map(|n| node_text(n, source).to_string());

    // Тело функции
    let body_node = find_child_by_field(node, "body").or_else(|| find_child_by_kind(node, "block"));

    // Docstring
    let docstring = body_node.and_then(|b| extract_docstring(b, source));

    // Полный текст функции
    let body = node_text(node, source).to_string();

    // is_async: проверяем наличие "async" keyword перед def
    // В tree-sitter-python async_def — это "function_definition" с первым дочерним "async"
    // ИЛИ parent == "decorated_definition" и нода содержит async
    let is_async = is_async_function(node, source, parent_kind);

    // Хеш тела функции
    let node_hash = sha256_hex(&body);

    // Вставляем функцию
    let func = ParsedFunction {
        name: name.clone(),
        qualified_name,
        line_start,
        line_end,
        args,
        return_type,
        docstring,
        body,
        is_async,
        node_hash,
        ..Default::default()
    };
    ctx.functions.push(func);

    visit_signature(node, ctx, class_name, current_func, depth);

    // Рекурсивно обходим тело функции (для вложенных вызовов, переменных и т.д.)
    if let Some(body_node) =
        find_child_by_field(node, "body").or_else(|| find_child_by_kind(node, "block"))
    {
        let mut cursor = body_node.walk();
        for child in body_node.children(&mut cursor) {
            visit_node(
                child,
                ctx,
                class_name,
                Some(&name),
                body_node.kind(),
                depth + 1,
            );
        }
    }
}

/// Определить, является ли функция асинхронной.
/// В tree-sitter-python async def парсится как function_definition,
/// у которого первый именованный дочерний элемент — "async".
fn is_async_function(node: tree_sitter::Node, source: &[u8], _parent_kind: &str) -> bool {
    // Ищем "async" среди дочерних узлов до "def"
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let kind = child.kind();
        if kind == "async" {
            return true;
        }
        if kind == "def" || kind == "identifier" {
            break;
        }
        // Проверяем текст узла типа keyword
        if node_text(child, source) == "async" {
            return true;
        }
    }
    false
}

/// Значения параметров по умолчанию и аннотации вычисляются при объявлении, их
/// вызывает окружающий код.
/// Отдельно от обхода самой функции: её кадр повторяется на каждом уровне вложенности.
fn visit_signature(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    depth: usize,
) {
    for field in ["type_parameters", "parameters", "return_type"] {
        if let Some(part) = node.child_by_field_name(field) {
            visit_node(part, ctx, class_name, current_func, node.kind(), depth + 1);
        }
    }
}

/// `type Alias = int` (Python 3.12) — тип, как псевдонимы в других языках.
///
/// `type(obj).поле = 1` грамматика отдаёт так же, но это вызов функции `type`.
fn visit_type_alias(node: tree_sitter::Node, ctx: &mut VisitContext, current_func: Option<&str>) {
    let source = ctx.source;
    if node
        .child_by_field_name("left")
        .is_some_and(|left| node_text(left, source).starts_with('('))
    {
        ctx.calls.push(ParsedCall {
            caller: current_func.unwrap_or("<module>").to_string(),
            callee: "type".to_string(),
            line: node.start_position().row + 1,
        });
        return;
    }
    let text = |field| {
        node.child_by_field_name(field)
            .map(|n| node_text(n, source).to_string())
    };
    // У обобщённого псевдонима слева стоит `Alias[T]`.
    let name = text("left")
        .and_then(|left| left.split('[').next().map(|n| n.trim().to_string()))
        .filter(|name| !name.is_empty());
    let Some(name) = name else { return };
    let body = node_text(node, source).to_string();
    ctx.classes.push(ParsedClass {
        name,
        line_start: node.start_position().row + 1,
        line_end: node.end_position().row + 1,
        bases: text("right"),
        docstring: None,
        node_hash: sha256_hex(&body),
        body,
    });
}

/// Обработать class_definition
fn visit_class(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    current_func: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;

    // Имя класса
    let name = find_child_by_field(node, "name")
        .or_else(|| find_child_by_kind(node, "identifier"))
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if name.is_empty() {
        return;
    }

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    // Базовые классы (argument_list)
    let bases = find_child_by_field(node, "superclasses")
        .or_else(|| find_child_by_kind(node, "argument_list"))
        .map(|n| node_text(n, source).to_string());

    // Тело класса
    let body_node = find_child_by_field(node, "body").or_else(|| find_child_by_kind(node, "block"));

    // Docstring
    let docstring = body_node.and_then(|b| extract_docstring(b, source));

    // Полный текст класса
    let body = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body);

    ctx.classes.push(ParsedClass {
        name: name.clone(),
        line_start,
        line_end,
        bases,
        docstring,
        body,
        node_hash,
    });

    // `class A(make_base(), metaclass=meta())`
    if let Some(superclasses) = node.child_by_field_name("superclasses") {
        visit_node(
            superclasses,
            ctx,
            None,
            current_func,
            node.kind(),
            depth + 1,
        );
    }

    // Рекурсивно обходим тело класса, передавая имя класса
    if let Some(body_node) =
        find_child_by_field(node, "body").or_else(|| find_child_by_kind(node, "block"))
    {
        let mut cursor = body_node.walk();
        for child in body_node.children(&mut cursor) {
            visit_node(
                child,
                ctx,
                Some(&name),
                current_func,
                body_node.kind(),
                depth + 1,
            );
        }
    }
}

/// Обработать import_statement и import_from_statement
fn visit_import(node: tree_sitter::Node, ctx: &mut VisitContext, is_from: bool) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    if !is_from {
        // import os, sys, os.path as op
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "dotted_name" => {
                    ctx.imports.push(ParsedImport {
                        module: Some(node_text(child, source).to_string()),
                        name: None,
                        alias: None,
                        line,
                        kind: "import".to_string(),
                    });
                }
                "aliased_import" => {
                    // aliased_import: dotted_name "as" identifier
                    let module = find_child_by_kind(child, "dotted_name")
                        .map(|n| node_text(n, source).to_string());
                    let alias = find_child_by_field(child, "alias")
                        .or_else(|| find_child_by_kind(child, "identifier"))
                        .map(|n| node_text(n, source).to_string());
                    ctx.imports.push(ParsedImport {
                        module,
                        name: None,
                        alias,
                        line,
                        kind: "import".to_string(),
                    });
                }
                _ => {}
            }
        }
    } else {
        // from os.path import join, exists
        // from django.db import models as db_models
        // from __future__ import annotations — отдельный узел без имени модуля
        let module = if node.kind() == "future_import_statement" {
            Some("__future__".to_string())
        } else {
            node.child_by_field_name("module_name")
                .map(|n| node_text(n, source).to_string())
        };

        // Импортируемые имена
        let mut cursor = node.walk();
        let mut found_name = false;
        for child in node.children(&mut cursor) {
            match child.kind() {
                "dotted_name" => {
                    // Имя (не модуль — модуль уже извлечён через field)
                    if found_name {
                        ctx.imports.push(ParsedImport {
                            module: module.clone(),
                            name: Some(node_text(child, source).to_string()),
                            alias: None,
                            line,
                            kind: "from".to_string(),
                        });
                    }
                    found_name = true; // первый dotted_name — это модуль, остальные — имена
                }
                "import" => {
                    // Ключевое слово import — после него идут имена
                    found_name = true;
                }
                "aliased_import" => {
                    let name_node = find_child_by_kind(child, "dotted_name")
                        .or_else(|| find_child_by_kind(child, "identifier"));
                    let name = name_node.map(|n| node_text(n, source).to_string());
                    let alias = child
                        .child_by_field_name("alias")
                        .map(|n| node_text(n, source).to_string());
                    ctx.imports.push(ParsedImport {
                        module: module.clone(),
                        name,
                        alias,
                        line,
                        kind: "from".to_string(),
                    });
                }
                "identifier" => {
                    if found_name {
                        ctx.imports.push(ParsedImport {
                            module: module.clone(),
                            name: Some(node_text(child, source).to_string()),
                            alias: None,
                            line,
                            kind: "from".to_string(),
                        });
                    }
                }
                "wildcard_import" => {
                    ctx.imports.push(ParsedImport {
                        module: module.clone(),
                        name: Some("*".to_string()),
                        alias: None,
                        line,
                        kind: "from".to_string(),
                    });
                }
                _ => {}
            }
        }
    }
}

/// Обработать вызов функции (call)
fn visit_call(node: tree_sitter::Node, ctx: &mut VisitContext, current_func: Option<&str>) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    // Callee: имя из поля function (`obj.method` → `method`)
    let callee = match node
        .child_by_field_name("function")
        .and_then(|n| callee_name(n, source))
    {
        Some(name) => name,
        None => return,
    };

    // Caller: имя ближайшей функции-контейнера или "<module>"
    let caller = current_func.unwrap_or("<module>").to_string();

    ctx.calls.push(ParsedCall {
        caller,
        callee,
        line,
    });
}

/// Обработать присваивание переменной на уровне модуля
fn visit_assignment(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    // Левая часть: поле left или первый дочерний узел
    let name_node = node.child_by_field_name("left").or_else(|| node.child(0));
    // `a = b = load()`: второе присваивание лежит в правой части первого.
    let mut value_node = node.child_by_field_name("right");
    while let Some(next) = value_node.filter(|n| n.kind() == "assignment") {
        value_node = next.child_by_field_name("right");
    }
    if let Some(next) = node
        .child_by_field_name("right")
        .filter(|n| n.kind() == "assignment")
    {
        visit_assignment(next, ctx);
    }
    let name = match name_node {
        Some(n) => {
            let text = node_text(n, source).to_string();
            if text.is_empty() || text == "=" {
                return;
            }
            text
        }
        None => return,
    };

    // Правая часть: поле right или третий дочерний элемент
    let value = value_node
        .or_else(|| {
            // assignment: left "=" right — right это child(2)
            node.child(2)
        })
        .map(|n| {
            let text = node_text(n, source).to_string();
            // Обрезаем до 200 символов (безопасно для UTF-8)
            if text.chars().count() > 200 {
                text.chars().take(200).collect::<String>()
            } else {
                text
            }
        });

    // `a, b = 1, 2`: каждое имя — своя переменная.
    if let Some(list) =
        name_node.filter(|n| matches!(n.kind(), "pattern_list" | "tuple_pattern" | "list_pattern"))
    {
        let mut cursor = list.walk();
        for item in list.named_children(&mut cursor) {
            if item.kind() == "identifier" {
                ctx.variables.push(ParsedVariable {
                    name: node_text(item, source).to_string(),
                    value: value.clone(),
                    line,
                });
            }
        }
        return;
    }
    ctx.variables.push(ParsedVariable { name, value, line });
}

/// Главная функция парсинга Python-файла
fn parse_python(source: &str) -> Result<ParseResult> {
    let mut ts_parser = tree_sitter::Parser::new();
    ts_parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .map_err(|e| anyhow!("Ошибка установки языка tree-sitter-python: {}", e))?;

    // Дедлайн разбора — страховка от нелинейной деградации tree-sitter на
    // патологическом вводе (минифицированные и сгенерированные файлы).
    #[allow(deprecated)]
    ts_parser.set_timeout_micros(PARSE_TIMEOUT_MS * 1000);

    let tree = ts_parser
        .parse(source, None)
        .ok_or_else(|| anyhow!("tree-sitter не смог распарсить файл"))?;

    let root = tree.root_node();
    let source_bytes = source.as_bytes();

    // Количество строк
    let lines_total = source.lines().count();

    // Обход AST
    let mut ctx = VisitContext::new(source_bytes);
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        visit_node(child, &mut ctx, None, None, "module", 0);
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
    fn test_parse_simple_function() {
        let parser = PythonParser::new();
        let source = r#"
def hello(name: str) -> str:
    """Приветствие."""
    return f"Hello, {name}!"
"#;
        let result = parser.parse(source, "test.py").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "hello");
        assert!(result.functions[0].docstring.is_some());
        assert!(!result.functions[0].is_async);
    }

    #[test]
    fn test_parse_class_with_methods() {
        let parser = PythonParser::new();
        let source = r#"
class MyClass(Base):
    """Мой класс."""

    def method_one(self):
        pass

    def method_two(self, x):
        return x * 2
"#;
        let result = parser.parse(source, "test.py").unwrap();
        assert_eq!(result.classes.len(), 1);
        assert_eq!(result.classes[0].name, "MyClass");
        assert_eq!(result.functions.len(), 2);
        // Методы должны иметь qualified_name
        assert_eq!(
            result.functions[0].qualified_name,
            Some("MyClass.method_one".to_string())
        );
        assert_eq!(
            result.functions[1].qualified_name,
            Some("MyClass.method_two".to_string())
        );
    }

    #[test]
    fn test_parse_imports() {
        let parser = PythonParser::new();
        let source = r#"
import os
import sys
from os.path import join, exists
from django.db import models as db_models
"#;
        let result = parser.parse(source, "test.py").unwrap();
        assert!(result.imports.len() >= 4);
    }

    #[test]
    fn test_parse_calls() {
        let parser = PythonParser::new();
        let source = r#"
def process():
    data = fetch_data()
    result = transform(data)
    save(result)

print("done")
"#;
        let result = parser.parse(source, "test.py").unwrap();
        // Вызовы внутри process: fetch_data, transform, save
        // Вызов на уровне модуля: print
        assert!(result.calls.len() >= 4);
        let module_call = result.calls.iter().find(|c| c.callee == "print");
        assert!(module_call.is_some());
        assert_eq!(module_call.unwrap().caller, "<module>");
    }

    /// Цепочка `json.dumps(payload).encode()` даёт ДВА ребра с именами
    /// методов, а не одно с текстом выражения.
    #[test]
    fn test_parse_calls_are_plain_names() {
        let parser = PythonParser::new();
        let source = r#"
def post(payload):
    body = json.dumps(payload).encode()
    handlers[0]()
    return body
"#;
        let result = parser.parse(source, "test.py").unwrap();
        let names: Vec<&str> = result.calls.iter().map(|c| c.callee.as_str()).collect();

        assert!(names.contains(&"dumps"), "callee: {names:?}");
        assert!(names.contains(&"encode"), "callee: {names:?}");
        assert!(
            !names.iter().any(|n| n.contains('(') || n.contains('.')),
            "в callee попал текст выражения: {names:?}"
        );
    }

    #[test]
    fn test_parse_async_function() {
        let parser = PythonParser::new();
        let source = r#"
async def fetch(url):
    response = await get(url)
    return response
"#;
        let result = parser.parse(source, "test.py").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert!(result.functions[0].is_async);
    }

    #[test]
    fn test_parse_module_variables() {
        let parser = PythonParser::new();
        let source = r#"
MAX_RETRIES = 3
API_URL = "https://api.example.com"
DEBUG = True

def main():
    local_var = 42
"#;
        let result = parser.parse(source, "test.py").unwrap();
        // Только модульные переменные, не локальные
        assert!(result.variables.len() >= 3);
        assert!(result.variables.iter().any(|v| v.name == "MAX_RETRIES"));
    }

    /// `from __future__` грамматика отдаёт отдельным узлом.
    #[test]
    fn test_parse_python_future_import() {
        let imports: Vec<_> = PythonParser::new()
            .parse(
                "from __future__ import annotations, division as d\nfrom a import b\n",
                "a",
            )
            .unwrap()
            .imports
            .iter()
            .map(|i| {
                let text = |v: &Option<String>| v.clone().unwrap_or_default();
                (text(&i.module), text(&i.name), text(&i.alias))
            })
            .collect();
        let expected = [
            ("__future__", "annotations", ""),
            ("__future__", "division", "d"),
            ("a", "b", ""),
        ];
        let expected: Vec<_> = expected
            .iter()
            .map(|(m, n, a)| (m.to_string(), n.to_string(), a.to_string()))
            .collect();
        assert_eq!(imports, expected);
    }
}
