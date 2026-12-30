use anyhow::{anyhow, Result};

use super::callee::callee_name;
use super::types::too_deep;
use super::types::{
    sha256_hex, ParseResult, ParsedCall, ParsedClass, ParsedFunction, ParsedImport, ParsedVariable,
    PARSE_TIMEOUT_MS,
};
use super::LanguageParser;

/// Парсер JavaScript-файлов на основе tree-sitter
pub struct JavaScriptParser;

impl Default for JavaScriptParser {
    fn default() -> Self {
        Self::new()
    }
}

impl JavaScriptParser {
    pub fn new() -> Self {
        JavaScriptParser
    }
}

impl LanguageParser for JavaScriptParser {
    fn language_name(&self) -> &str {
        "javascript"
    }

    fn file_extensions(&self) -> &[&str] {
        &["js", "jsx"]
    }

    fn parse(&self, source: &str, _file_path: &str) -> Result<ParseResult> {
        parse_javascript(source, false)
    }
}

/// Получить текст узла AST из байтового среза
fn node_text<'a>(node: tree_sitter::Node<'a>, source: &'a [u8]) -> &'a str {
    node.utf8_text(source).unwrap_or("")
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

/// Извлечь JSDoc-комментарий перед узлом (comment, начинающийся с /**).
/// Смотрим непосредственного предыдущего соседа: прежний вариант перебирал ВСЕХ
/// детей родителя от начала файла до текущего узла, то есть стоил тем дороже,
/// чем дальше объявление от начала.
fn extract_jsdoc(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let prev = node.prev_sibling()?;
    if prev.kind() == "comment" {
        let text = node_text(prev, source);
        if text.starts_with("/**") {
            return Some(text.to_string());
        }
    }
    None
}

/// Контекст обхода AST JavaScript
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

/// Рекурсивный обход узла AST JavaScript
fn visit_node(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    parent_kind: &str,
    depth: usize,
) {
    // Ограничение глубины во избежание переполнения стека
    if too_deep(depth) {
        return;
    }

    match node.kind() {
        "function_declaration" | "generator_function_declaration" => {
            visit_function_declaration(node, ctx, class_name, current_func, depth);
        }
        "function" => {
            // Анонимная функция — только если это выражение-значение переменной
            // (обрабатывается в visit_variable_declarator)
        }
        "method_definition" => {
            visit_method_definition(node, ctx, class_name, current_func, depth);
        }
        "class_declaration" | "class" => {
            visit_class(node, ctx, current_func, depth);
        }
        "import_declaration" | "import_statement" => {
            visit_import(node, ctx);
        }
        "call_expression" => {
            visit_call(node, ctx, current_func);
            // Обходим ВСЕХ детей: вложенный вызов бывает и в получателе
            // цепочки (`fetch(url).then(..)`), не только в аргументах.
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
            }
        }
        "field_definition" if is_function_field(node) => {
            visit_variable_declarator(node, ctx, class_name, current_func, parent_kind, depth);
        }
        "lexical_declaration" | "variable_declaration" => {
            // const/let/var объявления на верхнем уровне программы — переменные и стрелочные функции
            visit_variable_declaration(node, ctx, class_name, current_func, parent_kind, depth);
        }
        "pair" | "assignment_expression" => {
            visit_named_value(node, ctx, class_name, current_func, depth);
        }
        "export_statement" => {
            collect_reexports(node, ctx.source, &mut ctx.imports);
            // export default function / export const / export class
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                match child.kind() {
                    "function_declaration" => {
                        visit_function_declaration(child, ctx, class_name, current_func, depth);
                    }
                    "class_declaration" => {
                        visit_class(child, ctx, current_func, depth);
                    }
                    "lexical_declaration" | "variable_declaration" => {
                        visit_variable_declaration(
                            child,
                            ctx,
                            class_name,
                            current_func,
                            node.kind(),
                            depth,
                        );
                    }
                    _ => {
                        visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
                    }
                }
            }
        }
        _ => {
            // Рекурсивно обходим дочерние узлы
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
            }
        }
    }
}

/// `class A extends mixin(B)` и декораторы.
/// Отдельно от обхода самой функции: её кадр повторяется на каждом уровне вложенности.
fn visit_heritage(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    current_func: Option<&str>,
    depth: usize,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if matches!(child.kind(), "class_heritage" | "decorator") {
            visit_node(child, ctx, None, current_func, node.kind(), depth + 1);
        }
    }
}

/// Значения параметров по умолчанию: `function f(a = load())`. Вызываются при
/// вызове самой функции.
fn visit_parameters(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    name: &str,
    depth: usize,
) {
    for field in ["parameters", "parameter"] {
        if let Some(parameters) = node.child_by_field_name(field) {
            visit_node(
                parameters,
                ctx,
                class_name,
                Some(name),
                node.kind(),
                depth + 1,
            );
        }
    }
}

/// К чему приклеен вызов или обращение: `f` в `f(1)` и в `f.x`.
pub(super) fn glued_to(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    node.child_by_field_name("function")
        .or_else(|| node.child_by_field_name("object"))
}

/// `const f = () => {…}` без точки с запятой, а следующая строка начата скобкой:
/// грамматика читает её как вызов функции, хотя стрелочную функцию без скобок вызвать
/// нельзя. Возвращает функцию и приклеенные к ней узлы.
pub(super) fn detached_arrow(
    value: tree_sitter::Node,
) -> (tree_sitter::Node, Vec<tree_sitter::Node>) {
    let (mut inner, mut glued) = (value, Vec::new());
    while let Some(next) = glued_to(inner) {
        glued.push(inner);
        inner = next;
    }
    if inner.kind() != "arrow_function" {
        return (value, Vec::new());
    }
    glued.reverse();
    (inner, glued)
}

/// Текст объявления `node` до конца его функции `value`.
pub(super) fn declaration_text(
    node: tree_sitter::Node,
    value: tree_sitter::Node,
    source: &[u8],
) -> String {
    let text = &source[node.start_byte()..value.end_byte()];
    std::str::from_utf8(text).unwrap_or_default().to_string()
}

/// Функция, которой дали имя присваиванием или ключом объекта:
/// `exports.load = function () {…}`, `{ load: () => … }`. Третье значение —
/// приклеенные к функции узлы, см. `detached_arrow`.
fn named_function<'t>(
    node: tree_sitter::Node<'t>,
    source: &[u8],
) -> Option<(String, tree_sitter::Node<'t>, Vec<tree_sitter::Node<'t>>)> {
    let (target, value) = match node.kind() {
        "pair" => (
            node.child_by_field_name("key")?,
            node.child_by_field_name("value")?,
        ),
        "assignment_expression" => {
            let left = node.child_by_field_name("left")?;
            let name = left.child_by_field_name("property").unwrap_or(left);
            (name, node.child_by_field_name("right")?)
        }
        _ => return None,
    };
    let (value, glued) = detached_arrow(value);
    let function = matches!(
        value.kind(),
        "arrow_function" | "function_expression" | "generator_function"
    );
    let plain = matches!(target.kind(), "identifier" | "property_identifier");
    (function && plain).then(|| (node_text(target, source).to_string(), value, glued))
}

/// Обойти инструкцию, которую грамматика приклеила к стрелочной функции: её вызовы
/// принадлежат коду вокруг функции.
fn visit_glued(
    glued: Vec<tree_sitter::Node>,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    depth: usize,
) {
    for outer in glued {
        if outer.kind() == "call_expression" {
            visit_call(outer, ctx, current_func);
        }
        let function = glued_to(outer);
        let mut cursor = outer.walk();
        for child in outer.children(&mut cursor) {
            if Some(child) != function {
                visit_node(
                    child,
                    ctx,
                    class_name,
                    current_func,
                    outer.kind(),
                    depth + 1,
                );
            }
        }
    }
}

/// Ключ объекта или присваивание: функция получает их имя, остальное обходится как есть.
/// Отдельно от обхода самой функции: её кадр повторяется на каждом уровне вложенности.
fn visit_named_value(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    depth: usize,
) {
    if let Some((name, value, glued)) = named_function(node, ctx.source) {
        visit_named_function(node, name, value, ctx, class_name, depth);
        visit_glued(glued, ctx, class_name, current_func, depth);
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
    }
}

fn visit_named_function(
    node: tree_sitter::Node,
    name: String,
    value: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;
    let args = value
        .child_by_field_name("parameters")
        .or_else(|| value.child_by_field_name("parameter"))
        .map(|n| node_text(n, source).to_string());
    let body = declaration_text(node, value, source);
    ctx.functions.push(ParsedFunction {
        name: name.clone(),
        qualified_name: None,
        line_start: node.start_position().row + 1,
        line_end: value.end_position().row + 1,
        args,
        return_type: None,
        docstring: extract_jsdoc(node, source),
        is_async: is_async_node(value, source),
        node_hash: sha256_hex(&body),
        body,
        ..Default::default()
    });
    visit_parameters(value, ctx, class_name, &name, depth);
    if let Some(body) = value.child_by_field_name("body") {
        visit_node(body, ctx, class_name, Some(&name), value.kind(), depth + 1);
    }
}

/// Обработать function_declaration
fn visit_function_declaration(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    _current_func: Option<&str>,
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

    let qualified_name = class_name.map(|cn| format!("{}.{}", cn, name));
    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    // Параметры
    let args = node
        .child_by_field_name("parameters")
        .map(|n| node_text(n, source).to_string());

    // is_async: ищем "async" среди дочерних узлов перед именем функции
    let is_async = is_async_node(node, source);

    // JSDoc
    let docstring = extract_jsdoc(node, source);

    let body = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body);

    let func = ParsedFunction {
        name: name.clone(),
        qualified_name,
        line_start,
        line_end,
        args,
        return_type: None,
        docstring,
        body,
        is_async,
        node_hash,
        ..Default::default()
    };
    ctx.functions.push(func);

    visit_parameters(node, ctx, class_name, &name, depth);

    // Рекурсивно обходим тело функции
    if let Some(body_node) = node.child_by_field_name("body") {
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

/// Обработать method_definition внутри класса
fn visit_method_definition(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;

    // Имя метода: поле name
    let name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if name.is_empty() {
        return;
    }

    // qualified_name: ClassName.methodName
    let qualified_name = class_name.map(|cn| format!("{}.{}", cn, name));

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    // Параметры — поле самого method_definition
    let args = node
        .child_by_field_name("parameters")
        .map(|n| node_text(n, source).to_string());

    let is_async = is_async_node(node, source);

    let docstring = extract_jsdoc(node, source);
    let body = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body);

    ctx.functions.push(ParsedFunction {
        name: name.clone(),
        qualified_name,
        line_start,
        line_end,
        args,
        return_type: None,
        docstring,
        body,
        is_async,
        node_hash,
        ..Default::default()
    });

    // `[key()]() {}`: имя вычисляется при объявлении класса.
    if let Some(key) = node
        .child_by_field_name("name")
        .filter(|n| n.kind() == "computed_property_name")
    {
        visit_node(key, ctx, class_name, current_func, node.kind(), depth + 1);
    }
    visit_parameters(node, ctx, class_name, &name, depth);

    // Рекурсивно обходим тело метода
    if let Some(body_node) = node.child_by_field_name("body") {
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

/// Обработать объявление переменной (const/let/var) — извлекаем переменные и стрелочные функции
fn visit_variable_declaration(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    parent_kind: &str,
    depth: usize,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "variable_declarator" {
            visit_variable_declarator(child, ctx, class_name, current_func, parent_kind, depth);
        } else {
            // Обходим другие дочерние (например, вызовы в инициализаторах)
            visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
        }
    }
}

/// Обработать variable_declarator: const add = (a, b) => a + b, а также поле класса,
/// значение которого — функция
fn visit_variable_declarator(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    parent_kind: &str,
    depth: usize,
) {
    let source = ctx.source;

    // У поля класса имя лежит в `property`
    let name_node = node
        .child_by_field_name("name")
        .or_else(|| node.child_by_field_name("property"));
    let value_node = node.child_by_field_name("value");

    let var_name = name_node
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if var_name.is_empty() {
        return;
    }

    if let Some(val) = value_node {
        let (val, glued) = detached_arrow(val);
        match val.kind() {
            "arrow_function" | "function_expression" | "generator_function" => {
                // Стрелочная функция или function expression — трактуем как функцию
                let line_start = node.start_position().row + 1;
                let line_end = val.end_position().row + 1;

                let qualified_name = class_name.map(|cn| format!("{}.{}", cn, var_name));

                let args = val
                    .child_by_field_name("parameters")
                    .map(|n| node_text(n, source).to_string())
                    // Одиночный параметр стрелочной функции: `x => x+1`
                    .or_else(|| {
                        val.child_by_field_name("parameter")
                            .map(|n| node_text(n, source).to_string())
                    });

                let is_async = is_async_node(val, source);
                let doc_node = if node.kind() == "variable_declarator" {
                    node.parent().unwrap_or(node)
                } else {
                    node
                };
                let docstring = extract_jsdoc(doc_node, source);
                let body = declaration_text(node, val, source);
                let node_hash = sha256_hex(&body);

                ctx.functions.push(ParsedFunction {
                    name: var_name.clone(),
                    qualified_name,
                    line_start,
                    line_end,
                    args,
                    return_type: None,
                    docstring,
                    body,
                    is_async,
                    node_hash,
                    ..Default::default()
                });

                visit_parameters(val, ctx, class_name, &var_name, depth);

                // Рекурсивно обходим тело
                if let Some(body_node) = val.child_by_field_name("body") {
                    // Обходим сам узел, а не его детей: телом бывает и
                    // выражение, `x => g(x)`.
                    visit_node(
                        body_node,
                        ctx,
                        class_name,
                        Some(&var_name),
                        val.kind(),
                        depth + 1,
                    );
                }
                visit_glued(glued, ctx, class_name, current_func, depth);
            }
            _ => {
                // Обычная переменная — сохраняем только на верхнем уровне программы
                if parent_kind == "program"
                    || parent_kind == "module"
                    || parent_kind == "export_statement"
                {
                    let value_text = node_text(val, source);
                    let value = if value_text.chars().count() > 200 {
                        value_text.chars().take(200).collect()
                    } else {
                        value_text.to_string()
                    };
                    ctx.variables.push(ParsedVariable {
                        name: var_name,
                        value: Some(value),
                        line: node.start_position().row + 1,
                    });
                }
                // Ищем вызовы внутри значения
                visit_node(val, ctx, class_name, current_func, node.kind(), depth + 1);
            }
        }
    }
}

/// Обработать class_declaration / class
fn visit_class(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    current_func: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;

    // Имя класса; у `export default class {…}` и `const A = class {…}` его нет
    let name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string());

    if let Some(name) = &name {
        let line_start = node.start_position().row + 1;
        let line_end = node.end_position().row + 1;

        // Базовые классы: узел class_heritage (extends X)
        // В tree-sitter-javascript это не поле, а дочерний узел типа "class_heritage"
        let bases =
            find_child_by_kind(node, "class_heritage").map(|n| node_text(n, source).to_string());

        let docstring = extract_jsdoc(node, source);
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
    }

    visit_heritage(node, ctx, current_func, depth);

    // Рекурсивно обходим тело класса
    if let Some(class_body) = node.child_by_field_name("body") {
        let mut cursor = class_body.walk();
        for child in class_body.children(&mut cursor) {
            visit_node(
                child,
                ctx,
                name.as_deref(),
                current_func,
                class_body.kind(),
                depth + 1,
            );
        }
    }
}

/// Обработать import_declaration
fn visit_import(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    // Источник импорта: поле source (string-literal "module-name")
    let module = node.child_by_field_name("source").map(|n| {
        // Убираем кавычки
        let text = node_text(n, source);
        text.trim_matches(|c| c == '"' || c == '\'').to_string()
    });

    // Импортируемые имена: import_clause
    let mut cursor = node.walk();
    let mut found_names = false;

    for child in node.children(&mut cursor) {
        if child.kind() == "import_clause" {
            found_names = true;
            // import DefaultExport, { Named1, Named2 as Alias } from "..."
            let mut clause_cursor = child.walk();
            for clause_child in child.children(&mut clause_cursor) {
                match clause_child.kind() {
                    "identifier" => {
                        // default import
                        ctx.imports.push(ParsedImport {
                            module: module.clone(),
                            name: Some(node_text(clause_child, source).to_string()),
                            alias: None,
                            line,
                            kind: "import".to_string(),
                        });
                    }
                    "namespace_import" => {
                        // import * as ns
                        let alias = find_child_by_kind(clause_child, "identifier")
                            .map(|n| node_text(n, source).to_string());
                        ctx.imports.push(ParsedImport {
                            module: module.clone(),
                            name: Some("*".to_string()),
                            alias,
                            line,
                            kind: "import".to_string(),
                        });
                    }
                    "named_imports" => {
                        // { Named1, Named2 as Alias }
                        let mut ni_cursor = clause_child.walk();
                        for import_spec in clause_child.children(&mut ni_cursor) {
                            if import_spec.kind() == "import_specifier" {
                                let spec_name = import_spec
                                    .child_by_field_name("name")
                                    .map(|n| node_text(n, source).to_string());
                                let spec_alias = import_spec
                                    .child_by_field_name("alias")
                                    .map(|n| node_text(n, source).to_string());
                                ctx.imports.push(ParsedImport {
                                    module: module.clone(),
                                    name: spec_name,
                                    alias: spec_alias,
                                    line,
                                    kind: "from".to_string(),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // Если нет import_clause — это `import "side-effect"`
    if !found_names {
        ctx.imports.push(ParsedImport {
            module,
            name: None,
            alias: None,
            line,
            kind: "import".to_string(),
        });
    }
}

/// Повторный экспорт — зависимость от модуля, как импорт: `export {a as b} from "m"`,
/// `export * from "m"`, `export * as ns from "m"`. Без `from` файл ничего не подключает.
pub(super) fn collect_reexports(
    node: tree_sitter::Node,
    source: &[u8],
    imports: &mut Vec<ParsedImport>,
) {
    let unquoted = |n: tree_sitter::Node| {
        node_text(n, source)
            .trim_matches(|c| c == '"' || c == '\'')
            .to_string()
    };
    let Some(module) = node.child_by_field_name("source").map(unquoted) else {
        return;
    };
    let mut add = |name: Option<String>, alias: Option<String>| {
        imports.push(ParsedImport {
            module: Some(module.clone()),
            name,
            alias,
            line: node.start_position().row + 1,
            kind: "export".to_string(),
        })
    };
    if let Some(clause) = find_child_by_kind(node, "export_clause") {
        let mut cursor = clause.walk();
        let mut empty = true;
        for spec in clause.children(&mut cursor) {
            if spec.kind() == "export_specifier" {
                let text = |field| spec.child_by_field_name(field).map(unquoted);
                add(text("name"), text("alias"));
                empty = false;
            }
        }
        if empty {
            add(None, None);
        }
    } else {
        let alias = find_child_by_kind(node, "namespace_export")
            .and_then(|n| n.named_child(0))
            .map(unquoted);
        add(Some("*".to_string()), alias);
    }
}

/// Модуль из `require('fs')`: вызов с одним строковым аргументом — это импорт, как в
/// Ruby. `require(переменная)` остаётся обычным вызовом.
pub(super) fn required_module(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let function = node.child_by_field_name("function")?;
    if function.kind() != "identifier" || node_text(function, source) != "require" {
        return None;
    }
    module_argument(node, source)
}

/// Модуль из `import('m')`: загрузка модуля во время работы.
pub(super) fn dynamic_import(node: tree_sitter::Node, source: &[u8]) -> Option<ParsedImport> {
    if node.child_by_field_name("function")?.kind() != "import" {
        return None;
    }
    Some(ParsedImport {
        module: Some(module_argument(node, source)?),
        name: None,
        alias: None,
        line: node.start_position().row + 1,
        kind: "import".to_string(),
    })
}

/// Единственный строковый аргумент вызова.
fn module_argument(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let args = node.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let mut values = args
        .named_children(&mut cursor)
        .filter(|n| n.kind() != "comment");
    let module = values.next().filter(|n| n.kind() == "string")?;
    if values.next().is_some() {
        return None;
    }
    let text = node_text(module, source).trim_matches(|c| c == '"' || c == '\'');
    (!text.is_empty()).then(|| text.to_string())
}

/// Функция ли значение поля класса: `area = (x) => x * 2`.
pub(super) fn is_function_field(node: tree_sitter::Node) -> bool {
    node.child_by_field_name("value").is_some_and(|v| {
        matches!(
            v.kind(),
            "arrow_function" | "function_expression" | "generator_function"
        )
    })
}

/// Обработать call_expression
fn visit_call(node: tree_sitter::Node, ctx: &mut VisitContext, current_func: Option<&str>) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    if let Some(module) = required_module(node, source) {
        ctx.imports.push(ParsedImport {
            module: Some(module),
            name: None,
            alias: None,
            line,
            kind: "require".to_string(),
        });
        return;
    }
    ctx.imports.extend(dynamic_import(node, source));

    // Callee: имя из поля function (`obj.method` → `method`)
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

/// Определить, является ли функция асинхронной (наличие "async" keyword)
fn is_async_node(node: tree_sitter::Node, source: &[u8]) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "async" {
            return true;
        }
        if node_text(child, source) == "async" {
            return true;
        }
    }
    false
}

/// Главная функция парсинга JavaScript/JSX
fn parse_javascript(source: &str, _is_jsx: bool) -> Result<ParseResult> {
    let mut ts_parser = tree_sitter::Parser::new();
    ts_parser
        .set_language(&tree_sitter_javascript::LANGUAGE.into())
        .map_err(|e| anyhow!("Ошибка установки языка tree-sitter-javascript: {}", e))?;

    // Дедлайн разбора — страховка от нелинейной деградации tree-sitter на
    // патологическом вводе (минифицированные и сгенерированные файлы).
    #[allow(deprecated)]
    ts_parser.set_timeout_micros(PARSE_TIMEOUT_MS * 1000);

    let tree = ts_parser
        .parse(source, None)
        .ok_or_else(|| anyhow!("tree-sitter не смог распарсить файл"))?;

    let root = tree.root_node();
    let source_bytes = source.as_bytes();

    let lines_total = source.lines().count();

    let mut ctx = VisitContext::new(source_bytes);
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        visit_node(child, &mut ctx, None, None, "program", 0);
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
    fn test_parse_js_function() {
        let parser = JavaScriptParser::new();
        let source = "function hello(name) {\n  return `Hello ${name}`;\n}\n";
        let result = parser.parse(source, "test.js").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "hello");
        assert!(!result.functions[0].is_async);
    }

    #[test]
    fn test_parse_js_async_function() {
        let parser = JavaScriptParser::new();
        let source = "async function fetchData(url) {\n  const res = await fetch(url);\n  return res.json();\n}\n";
        let result = parser.parse(source, "test.js").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "fetchData");
        assert!(result.functions[0].is_async);
    }

    #[test]
    fn test_parse_js_class() {
        let parser = JavaScriptParser::new();
        let source = "class Animal {\n  constructor(name) {\n    this.name = name;\n  }\n  speak() {\n    return this.name;\n  }\n}\n";
        let result = parser.parse(source, "test.js").unwrap();
        assert_eq!(result.classes.len(), 1);
        assert_eq!(result.classes[0].name, "Animal");
        // Методы класса должны быть извлечены
        assert!(
            !result.functions.is_empty(),
            "ожидаем методы класса: {:?}",
            result.functions
        );
    }

    #[test]
    fn test_parse_js_arrow() {
        let parser = JavaScriptParser::new();
        let source = "const add = (a, b) => a + b;\n";
        let result = parser.parse(source, "test.js").unwrap();
        assert_eq!(
            result.functions.len(),
            1,
            "стрелочная функция должна быть в functions"
        );
        assert_eq!(result.functions[0].name, "add");
    }

    /// Поле класса — функция, только если его значение функция; `require` со строкой —
    /// импорт, с переменной — вызов (#212).
    #[test]
    fn test_parse_js_function_fields_and_require() {
        let parser = JavaScriptParser::new();
        let source = r#"
const { readFile } = require('fs');
const own = require(name);
class Box {
  /** Площадь */
  area = (x) => mul(x);
  old = function (y) { return y; };
  size = count();
  empty;
}
"#;
        let result = parser.parse(source, "a.js").unwrap();
        let names: Vec<_> = result
            .functions
            .iter()
            .filter_map(|f| f.qualified_name.as_deref())
            .collect();
        assert_eq!(names, ["Box.area", "Box.old"]);
        assert!(result.functions[0]
            .docstring
            .as_deref()
            .is_some_and(|d| d.contains("Площадь")));
        let imports: Vec<_> = result
            .imports
            .iter()
            .map(|i| (i.module.as_deref(), i.kind.as_str()))
            .collect();
        assert_eq!(imports, [(Some("fs"), "require")]);
        let calls: Vec<_> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                ("<module>", "require"),
                ("area", "mul"),
                ("<module>", "count")
            ]
        );
    }

    #[test]
    fn test_parse_js_import() {
        let parser = JavaScriptParser::new();
        let source = "import React from 'react';\nimport { useState, useEffect } from 'react';\n";
        let result = parser.parse(source, "test.js").unwrap();
        assert!(
            result.imports.len() >= 2,
            "ожидаем минимум 2 импорта, получили: {:?}",
            result.imports
        );
    }

    #[test]
    fn test_parse_js_class_with_extends() {
        let parser = JavaScriptParser::new();
        let source = "class Dog extends Animal {\n  speak() {\n    return 'Woof!';\n  }\n}\n";
        let result = parser.parse(source, "test.js").unwrap();
        assert_eq!(result.classes.len(), 1);
        assert_eq!(result.classes[0].name, "Dog");
        assert!(result.classes[0].bases.is_some());
    }

    #[test]
    fn test_parse_js_calls() {
        let parser = JavaScriptParser::new();
        let source = "function process() {\n  fetch('url');\n  console.log('done');\n}\n";
        let result = parser.parse(source, "test.js").unwrap();
        assert!(!result.calls.is_empty(), "ожидаем вызовы функций");
    }

    /// Вызовы из метода класса, вложенной стрелочной функции, стрелочной
    /// функции с выражением вместо тела и `function () {…}`.
    #[test]
    fn test_parse_js_calls_in_methods_and_arrows() {
        let parser = JavaScriptParser::new();
        let source = "class A { run(x) { return inMethod(x); } }\n\
function f(list) { return list.map(x => inArrow(x)); }\n\
const g = x => inShort(x);\n\
const h = function () { return inExpr(1); };\n\
const b = (x) => { const local = inBlock(x); return local; };\n";
        let result = parser.parse(source, "test.js").unwrap();
        let calls: Vec<(&str, &str)> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                ("run", "inMethod"),
                ("f", "map"),
                ("f", "inArrow"),
                ("g", "inShort"),
                ("h", "inExpr"),
                ("b", "inBlock"),
            ]
        );

        let names: Vec<&str> = result.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["run", "f", "g", "h", "b"]);
        assert_eq!(result.functions[0].args.as_deref(), Some("(x)"));
        // Функция записана функцией, а не ещё и переменной; `local` — локальная.
        assert!(result.variables.is_empty(), "{:?}", result.variables);
    }

    /// Генератор - такая же функция: и он сам, и его вызовы попадают в индекс.
    #[test]
    fn test_parse_js_generators() {
        let parser = JavaScriptParser::new();
        let source = r#"
function* plain() { yield one(); }
export function* exported() { yield* two(); }
const assigned = function* () { three(); };
class C { field = function* () { four(); }; *method() { five(); } }
"#;
        let result = parser.parse(source, "test.js").unwrap();
        let names: Vec<_> = result.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["plain", "exported", "assigned", "field", "method"]);
        let calls: Vec<_> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                ("plain", "one"),
                ("exported", "two"),
                ("assigned", "three"),
                ("field", "four"),
                ("method", "five"),
            ]
        );
    }

    /// Класс без имени в индекс не пишется, но его методы и вызовы из них видны.
    #[test]
    fn test_parse_js_calls_in_anonymous_classes() {
        let parser = JavaScriptParser::new();
        let source =
            "export default class extends Component { render() { return inDefault(); } }\n\
const A = class { run() { inExpression(); } };\n\
module.exports = class { stop() { inExports(); } };\n";
        let result = parser.parse(source, "test.js").unwrap();
        let calls: Vec<(&str, &str)> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                ("render", "inDefault"),
                ("run", "inExpression"),
                ("stop", "inExports"),
            ]
        );
        let names: Vec<&str> = result.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["render", "run", "stop"]);
        assert!(result.classes.is_empty(), "{:?}", result.classes);
    }

    /// Стрелочная функция без точки с запятой, за которой строка со скобки: функция своя,
    /// а вызовы той строки принадлежат коду вокруг.
    #[test]
    fn test_parse_js_arrow_before_a_bracket() {
        let source = "const load = async (a) => { inLoad() }\n(function(){ inNext() })()\nexports.save = () => { inSave() }\n[1, 2].forEach(step(3))\nconst value = make(1)(2)\n";
        let result = JavaScriptParser::new().parse(source, "a").unwrap();
        let functions: Vec<_> = result
            .functions
            .iter()
            .map(|f| (f.name.as_str(), f.body.as_str(), f.line_end))
            .collect();
        assert_eq!(
            functions,
            [
                ("load", "load = async (a) => { inLoad() }", 1),
                ("save", "exports.save = () => { inSave() }", 3),
            ]
        );
        let calls: Vec<_> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                ("load", "inLoad"),
                ("<module>", "inNext"),
                ("save", "inSave"),
                ("<module>", "forEach"),
                ("<module>", "step"),
                ("<module>", "make"),
            ]
        );
        let variables: Vec<_> = result.variables.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(variables, ["value"]);
    }

    /// Повторный экспорт и `import()` подключают модуль.
    #[test]
    fn test_parse_js_reexports_and_dynamic_import() {
        let imports: Vec<_> = JavaScriptParser::new()
            .parse("export {x, y as z} from 're1';\nexport * from 're2';\nexport * as w from 're3';\nconst d = import('dyn');\nconst n = import(name);\nexport {n};\n", "a")
            .unwrap()
            .imports
            .iter()
            .map(|i| {
                let text = |v: &Option<String>| v.clone().unwrap_or_default();
                (text(&i.module), text(&i.name), text(&i.alias))
            })
            .collect();
        let expected = [
            ("re1", "x", ""),
            ("re1", "y", "z"),
            ("re2", "*", ""),
            ("re3", "*", "w"),
            ("dyn", "", ""),
        ];
        let expected: Vec<_> = expected
            .iter()
            .map(|(m, n, a)| (m.to_string(), n.to_string(), a.to_string()))
            .collect();
        assert_eq!(imports, expected);
    }
}
