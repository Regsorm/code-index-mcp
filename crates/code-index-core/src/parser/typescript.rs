use anyhow::{anyhow, Result};

use super::callee::callee_name;
use super::types::too_deep;
use super::types::{
    sha256_hex, ParseResult, ParsedCall, ParsedClass, ParsedFunction, ParsedImport, ParsedVariable,
    PARSE_TIMEOUT_MS,
};
use super::LanguageParser;

/// Парсер TypeScript/TSX-файлов на основе tree-sitter
pub struct TypeScriptParser;

impl Default for TypeScriptParser {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeScriptParser {
    pub fn new() -> Self {
        TypeScriptParser
    }
}

impl LanguageParser for TypeScriptParser {
    fn language_name(&self) -> &str {
        "typescript"
    }

    fn file_extensions(&self) -> &[&str] {
        &["ts", "tsx"]
    }

    fn parse(&self, source: &str, file_path: &str) -> Result<ParseResult> {
        // Для .tsx используем LANGUAGE_TSX, для .ts — LANGUAGE_TYPESCRIPT
        let is_tsx = file_path.ends_with(".tsx");
        parse_typescript(source, is_tsx)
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

/// Определить, является ли функция/метод асинхронным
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

/// Контекст обхода AST TypeScript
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

/// Рекурсивный обход узла AST TypeScript
fn visit_node(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    parent_kind: &str,
    depth: usize,
) {
    if too_deep(depth) {
        return;
    }

    match node.kind() {
        "function_declaration" | "generator_function_declaration" => {
            visit_function_declaration(node, ctx, class_name, current_func, depth);
        }
        // `declare function f(): void;`. Перегрузки перед самой функцией — не она.
        "function_signature" if !has_implementation(node, ctx.source) => {
            visit_function_declaration(node, ctx, class_name, current_func, depth);
        }
        "internal_module" | "module" => {
            visit_namespace(node, ctx, class_name, current_func, depth);
        }
        "method_definition" | "method_signature" | "abstract_method_signature" => {
            visit_method_definition(node, ctx, class_name, current_func, depth);
        }
        "class_declaration" | "abstract_class_declaration" => {
            visit_class_node(node, ctx, current_func, "class", depth);
        }
        "interface_declaration" => {
            // Интерфейс — трактуем как класс с пометкой
            visit_class_node(node, ctx, current_func, "interface", depth);
        }
        "enum_declaration" => {
            visit_class_node(node, ctx, current_func, "enum", depth);
        }
        "type_alias_declaration" => {
            // type Alias = ... — трактуем как класс
            visit_type_alias(node, ctx);
        }
        "import_statement" => {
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
        "public_field_definition" if super::javascript::is_function_field(node) => {
            // Поле класса со стрелочной функцией; декоратор тоже может содержать вызов
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "decorator" {
                    visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
                }
            }
            visit_variable_declarator(node, ctx, class_name, current_func, parent_kind, depth);
        }
        "lexical_declaration" | "variable_declaration" => {
            visit_variable_declaration(node, ctx, class_name, current_func, parent_kind, depth);
        }
        "pair" | "assignment_expression" => {
            visit_named_value(node, ctx, class_name, current_func, depth);
        }
        "import_alias" => {
            visit_import_alias(node, ctx);
        }
        "export_statement" => {
            super::javascript::collect_reexports(node, ctx.source, &mut ctx.imports);
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                match child.kind() {
                    "function_declaration" => {
                        visit_function_declaration(child, ctx, class_name, current_func, depth);
                    }
                    "class_declaration" | "abstract_class_declaration" => {
                        visit_class_node(child, ctx, current_func, "class", depth);
                    }
                    "interface_declaration" => {
                        visit_class_node(child, ctx, current_func, "interface", depth);
                    }
                    "type_alias_declaration" => {
                        visit_type_alias(child, ctx);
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
            // Без своей ветки: кадр этой функции повторяется на каждом уровне вложенности.
            visit_tagged_template(node, ctx, current_func);
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
            }
        }
    }
}

/// `class A extends mixin(B)` и декораторы. Типы в угловых скобках не обходятся.
/// Отдельно от обхода самой функции: её кадр повторяется на каждом уровне вложенности.
fn visit_heritage(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    current_func: Option<&str>,
    depth: usize,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "decorator" {
            visit_node(child, ctx, None, current_func, node.kind(), depth + 1);
        }
    }
    if let Some(value) = find_child_by_kind(node, "class_heritage")
        .and_then(|heritage| find_child_by_kind(heritage, "extends_clause"))
        .and_then(|extends| extends.child_by_field_name("value"))
    {
        visit_node(value, ctx, None, current_func, node.kind(), depth + 1);
    }
}

/// Значения параметров по умолчанию и декораторы параметров. Типы не обходятся:
/// методы в них — не методы программы.
fn visit_parameters(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    name: &str,
    depth: usize,
) {
    let Some(parameters) = node.child_by_field_name("parameters") else {
        return;
    };
    let mut cursor = parameters.walk();
    for parameter in parameters.named_children(&mut cursor) {
        for field in ["decorator", "pattern", "value"] {
            let mut parts = parameter.walk();
            let parts: Vec<_> = parameter
                .children_by_field_name(field, &mut parts)
                .collect();
            for part in parts {
                visit_node(part, ctx, class_name, Some(name), node.kind(), depth + 1);
            }
        }
    }
}

/// Стоит ли рядом сама функция: тогда сигнатура — её перегрузка.
fn has_implementation(node: tree_sitter::Node, source: &[u8]) -> bool {
    let name = |n: tree_sitter::Node| {
        n.child_by_field_name("name")
            .map(|n| node_text(n, source).to_string())
    };
    let wanted = name(node);
    let holder = match node.parent() {
        Some(p) if p.kind() == "export_statement" => p.parent(),
        other => other,
    };
    let Some(holder) = holder else { return false };
    let mut cursor = holder.walk();
    let found = holder.named_children(&mut cursor).any(|child| {
        let function = match child.kind() {
            "export_statement" => child.child_by_field_name("declaration"),
            _ => Some(child),
        };
        function.is_some_and(|f| f.kind() == "function_declaration" && name(f) == wanted)
    });
    found
}

/// `namespace N {…}` — именованный контейнер, как `mod` в Rust. У `declare module
/// "x"` имени нет, обходится только содержимое.
fn visit_namespace(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;
    if let Some(name) = node
        .child_by_field_name("name")
        .filter(|n| n.kind() != "string")
    {
        let body = node_text(node, source).to_string();
        ctx.classes.push(ParsedClass {
            name: node_text(name, source).to_string(),
            line_start: node.start_position().row + 1,
            line_end: node.end_position().row + 1,
            bases: Some("namespace".to_string()),
            docstring: extract_jsdoc(node, source),
            node_hash: sha256_hex(&body),
            body,
        });
    }
    if let Some(body) = node.child_by_field_name("body") {
        let mut cursor = body.walk();
        for child in body.children(&mut cursor) {
            visit_node(child, ctx, class_name, current_func, body.kind(), depth + 1);
        }
    }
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
    let (value, glued) = super::javascript::detached_arrow(value);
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
        let function = super::javascript::glued_to(outer);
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
    let body = super::javascript::declaration_text(node, value, source);
    ctx.functions.push(ParsedFunction {
        name: name.clone(),
        qualified_name: None,
        line_start: node.start_position().row + 1,
        line_end: value.end_position().row + 1,
        args,
        return_type: value.child_by_field_name("return_type").map(|n| {
            node_text(n, source)
                .trim_start_matches(':')
                .trim()
                .to_string()
        }),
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

/// Обработать function_declaration (в том числе TypeScript с типами)
fn visit_function_declaration(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    _current_func: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;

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

    let args = node
        .child_by_field_name("parameters")
        .map(|n| node_text(n, source).to_string());

    // Тип возвращаемого значения: поле return_type
    let return_type = node.child_by_field_name("return_type").map(|n| {
        node_text(n, source)
            .trim_start_matches(':')
            .trim()
            .to_string()
    });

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
        return_type,
        docstring,
        body,
        is_async,
        node_hash,
        ..Default::default()
    });

    visit_parameters(node, ctx, class_name, &name, depth);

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

/// Обработать method_definition/method_signature
fn visit_method_definition(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;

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

    // Параметры и return_type могут быть напрямую или через поле value (function)
    let args = node
        .child_by_field_name("parameters")
        .or_else(|| {
            node.child_by_field_name("value")
                .and_then(|v| v.child_by_field_name("parameters"))
        })
        .map(|n| node_text(n, source).to_string());

    let return_type = node.child_by_field_name("return_type").map(|n| {
        node_text(n, source)
            .trim_start_matches(':')
            .trim()
            .to_string()
    });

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
        return_type,
        docstring,
        body,
        is_async,
        node_hash,
        ..Default::default()
    });

    if let Some(key) = node
        .child_by_field_name("name")
        .filter(|n| n.kind() == "computed_property_name")
    {
        visit_node(key, ctx, class_name, current_func, node.kind(), depth + 1);
    }
    visit_parameters(node, ctx, class_name, &name, depth);

    // Тело метода
    let body_node = node
        .child_by_field_name("value")
        .and_then(|v| v.child_by_field_name("body"))
        .or_else(|| node.child_by_field_name("body"));

    if let Some(body_node) = body_node {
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

/// Обработать class_declaration / interface_declaration / abstract_class_declaration / enum_declaration
fn visit_class_node(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    current_func: Option<&str>,
    kind_hint: &str,
    depth: usize,
) {
    let source = ctx.source;

    let name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if name.is_empty() {
        return;
    }

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    // Базовые классы (extends/implements) в грамматике — узлы-потомки, не поля
    let heritage_kind = if kind_hint == "interface" {
        "extends_type_clause"
    } else {
        "class_heritage"
    };
    let bases = find_child_by_kind(node, heritage_kind).map(|n| node_text(n, source).to_string());

    // Для интерфейсов и перечислений добавляем пометку в bases
    let bases = match kind_hint {
        "interface" => Some(match bases {
            Some(b) => format!("interface {}", b),
            None => "interface".to_string(),
        }),
        "enum" => Some("enum".to_string()),
        _ => bases,
    };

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

    visit_heritage(node, ctx, current_func, depth);

    // Рекурсивно обходим тело класса/интерфейса
    if let Some(class_body) = node.child_by_field_name("body") {
        let mut cursor = class_body.walk();
        for child in class_body.children(&mut cursor) {
            visit_node(
                child,
                ctx,
                Some(&name),
                current_func,
                class_body.kind(),
                depth + 1,
            );
        }
    }
}

/// Обработать type_alias_declaration: type Alias = SomeType
fn visit_type_alias(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;

    let name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if name.is_empty() {
        return;
    }

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    // Значение типа
    let bases = node
        .child_by_field_name("value")
        .map(|n| node_text(n, source).to_string());

    let body = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body);

    ctx.classes.push(ParsedClass {
        name,
        line_start,
        line_end,
        bases,
        docstring: None,
        body,
        node_hash,
    });
}

/// Обработать объявление переменной (const/let/var)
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
            visit_node(child, ctx, class_name, current_func, node.kind(), depth + 1);
        }
    }
}

/// Обработать variable_declarator, а также поле класса, значение которого — функция
fn visit_variable_declarator(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    parent_kind: &str,
    depth: usize,
) {
    let source = ctx.source;

    let var_name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if var_name.is_empty() {
        return;
    }

    let value_node = node.child_by_field_name("value");

    if let Some(val) = value_node {
        let (val, glued) = super::javascript::detached_arrow(val);
        match val.kind() {
            "arrow_function" | "function_expression" | "generator_function" => {
                let line_start = node.start_position().row + 1;
                let line_end = val.end_position().row + 1;

                let qualified_name = class_name.map(|cn| format!("{}.{}", cn, var_name));

                let args = val
                    .child_by_field_name("parameters")
                    .map(|n| node_text(n, source).to_string())
                    .or_else(|| {
                        val.child_by_field_name("parameter")
                            .map(|n| node_text(n, source).to_string())
                    });

                let return_type = val.child_by_field_name("return_type").map(|n| {
                    node_text(n, source)
                        .trim_start_matches(':')
                        .trim()
                        .to_string()
                });

                let is_async = is_async_node(val, source);
                let docstring = if node.kind() == "public_field_definition" {
                    extract_jsdoc(node, source)
                } else {
                    None
                };
                let body = super::javascript::declaration_text(node, val, source);
                let node_hash = sha256_hex(&body);

                ctx.functions.push(ParsedFunction {
                    name: var_name.clone(),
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
                });

                visit_parameters(val, ctx, class_name, &var_name, depth);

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
                visit_node(val, ctx, class_name, current_func, node.kind(), depth + 1);
            }
        }
    }
}

/// `import Short = Namespace.Inner;`
fn visit_import_alias(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let text = |at| {
        node.named_child(at)
            .map(|n| node_text(n, ctx.source).to_string())
    };
    let (alias, module) = (text(0), text(1));
    ctx.imports.push(ParsedImport {
        module,
        name: None,
        alias,
        line: node.start_position().row + 1,
        kind: "import".to_string(),
    });
}

/// Обработать import_statement (TypeScript)
fn visit_import(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    // import fs = require("fs"): модуль и имя лежат во вложенном узле
    let required = find_child_by_kind(node, "import_require_clause");
    let module = required
        .unwrap_or(node)
        .child_by_field_name("source")
        .map(|n| {
            let text = node_text(n, source);
            text.trim_matches(|c| c == '"' || c == '\'').to_string()
        });

    let mut cursor = node.walk();
    let mut found_names = false;

    for child in node.children(&mut cursor) {
        if child.kind() == "import_clause" {
            found_names = true;
            let mut clause_cursor = child.walk();
            for clause_child in child.children(&mut clause_cursor) {
                match clause_child.kind() {
                    "identifier" => {
                        ctx.imports.push(ParsedImport {
                            module: module.clone(),
                            name: Some(node_text(clause_child, source).to_string()),
                            alias: None,
                            line,
                            kind: "import".to_string(),
                        });
                    }
                    "namespace_import" => {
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

    if !found_names {
        let name = required
            .and_then(|n| find_child_by_kind(n, "identifier"))
            .map(|n| node_text(n, source).to_string());
        ctx.imports.push(ParsedImport {
            module,
            name,
            alias: None,
            line,
            kind: "import".to_string(),
        });
    }
}

/// Вызов `sql<Row>`…`` с одним параметром типа грамматика разбирает как два сравнения:
/// `(sql < Row) > `…``. Продолжение (`.execute()`) она относит к самой строке.
fn visit_tagged_template(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    current_func: Option<&str>,
) {
    let compares = |n: tree_sitter::Node, sign: &str| {
        n.kind() == "binary_expression"
            && n.child_by_field_name("operator")
                .is_some_and(|operator| operator.kind() == sign)
    };
    if !compares(node, ">") {
        return;
    }
    let (Some(typed), Some(mut text)) = (
        node.child_by_field_name("left"),
        node.child_by_field_name("right"),
    ) else {
        return;
    };
    if !compares(typed, "<") {
        return;
    }
    while let Some(inner) = super::javascript::glued_to(text) {
        text = inner;
    }
    let callee = typed
        .child_by_field_name("left")
        .filter(|_| text.kind() == "template_string")
        .and_then(|n| callee_name(n, ctx.source));
    if let Some(callee) = callee {
        ctx.calls.push(ParsedCall {
            caller: current_func.unwrap_or("<module>").to_string(),
            callee,
            line: node.start_position().row + 1,
        });
    }
}

/// Обработать call_expression
fn visit_call(node: tree_sitter::Node, ctx: &mut VisitContext, current_func: Option<&str>) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    if let Some(module) = super::javascript::required_module(node, source) {
        ctx.imports.push(ParsedImport {
            module: Some(module),
            name: None,
            alias: None,
            line,
            kind: "require".to_string(),
        });
        return;
    }
    ctx.imports
        .extend(super::javascript::dynamic_import(node, source));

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

/// Главная функция парсинга TypeScript/TSX
fn parse_typescript(source: &str, is_tsx: bool) -> Result<ParseResult> {
    let mut ts_parser = tree_sitter::Parser::new();

    if is_tsx {
        ts_parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TSX.into())
            .map_err(|e| anyhow!("Ошибка установки языка tree-sitter-tsx: {}", e))?;
    } else {
        ts_parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .map_err(|e| anyhow!("Ошибка установки языка tree-sitter-typescript: {}", e))?;
    }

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

    /// Перечисления — классы, поля со стрелочной функцией — функции, `require` со
    /// строкой — импорт (#212).
    #[test]
    fn test_parse_ts_enum_function_field_require() {
        let parser = TypeScriptParser::new();
        let source = r#"
export enum Color { Red, Green }
const enum Mode { On = 1 }
const fs = require("fs");
class Box {
  @Bind() area = (x: number): number => mul(x);
  size: number = count();
}
"#;
        let result = parser.parse(source, "a.ts").unwrap();
        let classes: Vec<_> = result
            .classes
            .iter()
            .map(|c| (c.name.as_str(), c.bases.as_deref()))
            .collect();
        assert_eq!(
            classes,
            [
                ("Color", Some("enum")),
                ("Mode", Some("enum")),
                ("Box", None)
            ]
        );
        assert_eq!(result.functions.len(), 1);
        assert_eq!(
            result.functions[0].qualified_name.as_deref(),
            Some("Box.area")
        );
        assert_eq!(result.functions[0].return_type.as_deref(), Some("number"));
        assert_eq!(result.imports.len(), 1);
        assert_eq!(result.imports[0].module.as_deref(), Some("fs"));
        let calls: Vec<_> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        assert_eq!(
            calls,
            [("<module>", "Bind"), ("area", "mul"), ("<module>", "count")]
        );
    }

    #[test]
    fn test_parse_ts_function() {
        let parser = TypeScriptParser::new();
        let source = "function greet(name: string): string {\n  return `Hello, ${name}`;\n}\n";
        let result = parser.parse(source, "test.ts").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "greet");
    }

    #[test]
    fn test_parse_ts_generators() {
        let parser = TypeScriptParser::new();
        let source = r#"
export function* plain(n: number): Generator<number> { yield one(n); }
const assigned = function* (n: number) { two(n); };
"#;
        let result = parser.parse(source, "test.ts").unwrap();
        let names: Vec<_> = result.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["plain", "assigned"]);
        let calls: Vec<_> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        assert_eq!(calls, [("plain", "one"), ("assigned", "two")]);
    }

    #[test]
    fn test_parse_ts_interface() {
        let parser = TypeScriptParser::new();
        let source = "interface User {\n  name: string;\n  age: number;\n}\n";
        let result = parser.parse(source, "test.ts").unwrap();
        assert_eq!(result.classes.len(), 1);
        assert_eq!(result.classes[0].name, "User");
        // Интерфейс должен иметь пометку
        assert!(result.classes[0]
            .bases
            .as_deref()
            .unwrap_or("")
            .contains("interface"));
    }

    #[test]
    fn test_parse_ts_class() {
        let parser = TypeScriptParser::new();
        let source = "class Service {\n  private name: string;\n  constructor(name: string) {\n    this.name = name;\n  }\n  getName(): string {\n    return this.name;\n  }\n}\n";
        let result = parser.parse(source, "test.ts").unwrap();
        assert_eq!(result.classes.len(), 1);
        assert_eq!(result.classes[0].name, "Service");
        assert!(!result.functions.is_empty());
    }

    #[test]
    fn test_parse_ts_type_alias() {
        let parser = TypeScriptParser::new();
        let source = "type UserId = string | number;\n";
        let result = parser.parse(source, "test.ts").unwrap();
        assert_eq!(result.classes.len(), 1);
        assert_eq!(result.classes[0].name, "UserId");
    }

    #[test]
    fn test_parse_ts_arrow() {
        let parser = TypeScriptParser::new();
        let source = "const multiply = (a: number, b: number): number => a * b;\n";
        let result = parser.parse(source, "test.ts").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "multiply");
    }

    #[test]
    fn test_parse_tsx_file() {
        let parser = TypeScriptParser::new();
        let source =
            "import React from 'react';\nfunction App() {\n  return <div>Hello</div>;\n}\n";
        let result = parser.parse(source, "test.tsx").unwrap();
        assert!(!result.functions.is_empty());
        assert!(result.functions.iter().any(|f| f.name == "App"));
    }

    /// Базовые классы и интерфейсы попадают в `bases`.
    #[test]
    fn test_parse_ts_bases() {
        let parser = TypeScriptParser::new();
        let source = "class A { }\n\
class B extends Base<string> implements One, Two { }\n\
abstract class C implements One { }\n\
interface I { }\n\
export interface J extends I, One { }\n";
        let result = parser.parse(source, "test.ts").unwrap();
        let bases: Vec<(&str, Option<&str>)> = result
            .classes
            .iter()
            .map(|c| (c.name.as_str(), c.bases.as_deref()))
            .collect();
        assert_eq!(
            bases,
            [
                ("A", None),
                ("B", Some("extends Base<string> implements One, Two")),
                ("C", Some("implements One")),
                ("I", Some("interface")),
                ("J", Some("interface extends I, One")),
            ]
        );
    }

    /// Стрелочная функция с выражением вместо тела, `function () {…}` и
    /// `await f<T>()`.
    #[test]
    fn test_parse_ts_calls_in_short_arrow_and_await() {
        let parser = TypeScriptParser::new();
        let source = "const g = (x: number) => inShort(x);\n\
const h = function () { return inExpr(1); };\n\
async function m() { return await inAwait<string>(1); }\n\
async function n() { return await api.inMember<string>(1); }\n\
async function p() { return (await handler)(1); }\n";
        let result = parser.parse(source, "test.ts").unwrap();
        let calls: Vec<(&str, &str)> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                ("g", "inShort"),
                ("h", "inExpr"),
                ("m", "inAwait"),
                ("n", "inMember"),
            ]
        );
        assert!(result.functions.iter().any(|f| f.name == "h"));
        assert!(result.variables.is_empty(), "{:?}", result.variables);
    }

    /// Стрелочная функция без точки с запятой, за которой строка со скобки: функция своя,
    /// а вызовы той строки принадлежат коду вокруг.
    #[test]
    fn test_parse_ts_arrow_before_a_bracket() {
        let source = "const load = async (a) => { inLoad() }\n(function(){ inNext() })()\nexports.save = () => { inSave() }\n[1, 2].forEach(step(3))\nconst value = make(1)(2)\n";
        let result = TypeScriptParser::new().parse(source, "a").unwrap();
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

    /// Шаблонная строка с параметрами типа — вызов, сравнения вызовом не становятся.
    #[test]
    fn test_parse_ts_tagged_templates_with_types() {
        let source = "async function run() {\n  await sql<User>`one`.execute(db());\n  const two = db.query<A, B>`two`;\n  plain`three`;\n  return left < mid > right;\n}\n";
        let result = TypeScriptParser::new().parse(source, "a.ts").unwrap();
        let calls: Vec<_> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str(), c.line))
            .collect();
        assert_eq!(
            calls,
            [
                ("run", "sql", 2),
                ("run", "execute", 2),
                ("run", "db", 2),
                ("run", "query", 3),
                ("run", "plain", 4),
            ]
        );
    }

    /// Повторный экспорт, `import()`, `import x = require()` и псевдоним пространства имён.
    #[test]
    fn test_parse_ts_reexports_and_import_equals() {
        let imports: Vec<_> = TypeScriptParser::new()
            .parse("export {x, y as z} from 're1';\nexport * from 're2';\nexport * as w from 're3';\nconst d = import('dyn');\nimport fs = require('fs');\nimport al = NS.Inner;\nimport 'side';\n", "a")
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
            ("fs", "fs", ""),
            ("NS.Inner", "", "al"),
            ("side", "", ""),
        ];
        let expected: Vec<_> = expected
            .iter()
            .map(|(m, n, a)| (m.to_string(), n.to_string(), a.to_string()))
            .collect();
        assert_eq!(imports, expected);
    }
}
