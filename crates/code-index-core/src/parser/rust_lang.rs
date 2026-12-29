use anyhow::{anyhow, Result};

use super::callee::callee_name;
use super::types::too_deep;
use super::types::{
    sha256_hex, ParseResult, ParsedCall, ParsedClass, ParsedFunction, ParsedImport, ParsedVariable,
    PARSE_TIMEOUT_MS,
};
use super::LanguageParser;

/// Парсер Rust-файлов на основе tree-sitter
pub struct RustParser;

impl Default for RustParser {
    fn default() -> Self {
        Self::new()
    }
}

impl RustParser {
    pub fn new() -> Self {
        RustParser
    }
}

impl LanguageParser for RustParser {
    fn language_name(&self) -> &str {
        "rust"
    }

    fn file_extensions(&self) -> &[&str] {
        &["rs"]
    }

    fn parse(&self, source: &str, _file_path: &str) -> Result<ParseResult> {
        parse_rust(source)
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

/// Извлечь doc-комментарий, предшествующий узлу: цепочку `line_comment`,
/// начинающихся с `///`, либо `block_comment` с `/**`.
/// Идём вверх по предыдущим соседям и останавливаемся на первом узле, который
/// цепочку прерывает. Прежний вариант перебирал ВСЕХ детей родителя от начала
/// файла до текущего узла, то есть стоил тем дороже, чем дальше объявление.
fn extract_doc_comment(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let mut doc_lines: Vec<String> = Vec::new();
    let mut cur = node.prev_sibling();

    while let Some(n) = cur {
        match n.kind() {
            "line_comment" => {
                let text = node_text(n, source);
                if !text.starts_with("///") {
                    // Обычный `//` прерывает цепочку doc-комментариев
                    break;
                }
                doc_lines.push(text.to_string());
            }
            "block_comment" => {
                let text = node_text(n, source);
                if text.starts_with("/**") {
                    doc_lines.push(text.to_string());
                }
                break;
            }
            // Любой другой узел между комментарием и определением обрывает цепочку
            _ => break,
        }
        cur = n.prev_sibling();
    }

    if doc_lines.is_empty() {
        None
    } else {
        doc_lines.reverse();
        Some(doc_lines.join("\n"))
    }
}

/// Контекст обхода AST Rust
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

/// Рекурсивный обход узла AST Rust.
/// - `impl_type` — имя типа из объемлющего `impl_item` (для qualified_name методов)
/// - `current_func` — имя ближайшей функции-контейнера (для caller у вызовов)
/// - `parent_kind` — kind родительского узла
fn visit_node(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    impl_type: Option<&str>,
    current_func: Option<&str>,
    parent_kind: &str,
    depth: usize,
) {
    // Ограничение глубины для защиты от переполнения стека
    if too_deep(depth) {
        return;
    }

    match node.kind() {
        "function_item" => {
            visit_function(node, ctx, impl_type, current_func, depth);
        }
        "impl_item" => {
            visit_impl(node, ctx, current_func, depth);
        }
        "struct_item" | "union_item" => {
            visit_type_decl(node, ctx, None);
        }
        // Псевдоним типа. Внутри `impl` и типажа это тип, связанный с ними.
        "type_item" if impl_type.is_none() => {
            let alias = node.child_by_field_name("type").map(|n| {
                node_text(n, ctx.source)
                    .chars()
                    .take(200)
                    .collect::<String>()
            });
            visit_type_decl(node, ctx, alias.as_deref());
        }
        "enum_item" => {
            visit_type_decl(node, ctx, Some("enum"));
        }
        "trait_item" => {
            visit_trait(node, ctx, current_func, depth);
        }
        "mod_item" => {
            visit_mod(node, ctx, current_func, depth);
        }
        "use_declaration" => {
            visit_use(node, ctx);
        }
        "extern_crate_declaration" => {
            visit_extern_crate(node, ctx);
        }
        "call_expression" => {
            visit_call_expr(node, ctx, current_func);
            // Обходим ВСЕХ детей: вложенный вызов бывает и в получателе
            // цепочки (`Self::f(x).context(..)` прячет `f` внутри узла-функции
            // внешнего вызова), не только в аргументах.
            let mut cur = node.walk();
            for child in node.children(&mut cur) {
                visit_node(child, ctx, impl_type, current_func, node.kind(), depth + 1);
            }
        }
        "method_call_expression" => {
            visit_method_call(node, ctx, current_func);
            let mut cur = node.walk();
            for child in node.children(&mut cur) {
                visit_node(child, ctx, impl_type, current_func, node.kind(), depth + 1);
            }
        }
        "token_tree" => {
            // Аргументы атрибута (`#[cfg(any(..))]`) — не код
            if parent_kind != "attribute" {
                visit_macro_tokens(node, ctx, impl_type, current_func, depth);
            }
        }
        "static_item" | "const_item" => {
            visit_static_const(node, ctx);
            if let Some(value) = node.child_by_field_name("value") {
                visit_node(value, ctx, impl_type, current_func, node.kind(), depth + 1);
            }
        }
        _ => {
            // На верхнем уровне модуля обходим let_declaration
            if node.kind() == "let_declaration" && parent_kind == "source_file" {
                visit_let_decl(node, ctx);
            }
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, impl_type, current_func, node.kind(), depth + 1);
            }
        }
    }
}

/// Обработать function_item (функция или метод)
fn visit_function(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    impl_type: Option<&str>,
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

    // qualified_name: для методов в impl — TypeName::method_name
    let qualified_name = impl_type.map(|t| format!("{}::{}", t, name));

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    // Параметры: поле parameters
    let args = node
        .child_by_field_name("parameters")
        .map(|n| node_text(n, source).to_string());

    // Тип возвращаемого значения: поле return_type
    let return_type = node
        .child_by_field_name("return_type")
        .map(|n| node_text(n, source).to_string());

    // is_async: проверяем наличие "async" keyword среди дочерних узлов
    let is_async = {
        let mut found = false;
        let mut cur = node.walk();
        for child in node.children(&mut cur) {
            if node_text(child, source) == "async" {
                found = true;
                break;
            }
        }
        found
    };

    // Doc-комментарий перед функцией
    let docstring = extract_doc_comment(node, source);

    // Полный текст функции
    let body = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body);

    let func_name = name.clone();
    ctx.functions.push(ParsedFunction {
        name,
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

    // Рекурсивно обходим тело функции
    if let Some(body_node) = node.child_by_field_name("body") {
        let mut cursor = body_node.walk();
        for child in body_node.children(&mut cursor) {
            visit_node(
                child,
                ctx,
                impl_type,
                Some(&func_name),
                body_node.kind(),
                depth + 1,
            );
        }
    }
}

/// Обработать impl_item — определяет контекст типа для методов
fn visit_impl(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    current_func: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;

    // Имя типа: поле type в impl_item
    // В tree-sitter-rust это поле называется "type", содержит type_identifier
    let type_name = node
        .child_by_field_name("type")
        .map(|n| node_text(n, source).to_string())
        // Если поле "type" не найдено — ищем первый type_identifier
        .or_else(|| {
            find_child_by_kind(node, "type_identifier").map(|n| node_text(n, source).to_string())
        })
        .unwrap_or_default();

    let impl_type = if type_name.is_empty() {
        None
    } else {
        Some(type_name.as_str())
    };

    // Обходим тело impl
    if let Some(body) = node.child_by_field_name("body") {
        let mut cursor = body.walk();
        for child in body.children(&mut cursor) {
            if child.kind() == "function_item" {
                visit_function(child, ctx, impl_type, current_func, depth);
            } else {
                visit_node(child, ctx, impl_type, current_func, body.kind(), depth + 1);
            }
        }
    }
}

/// Обработать struct_item или enum_item → classes
fn visit_type_decl(node: tree_sitter::Node, ctx: &mut VisitContext, kind_hint: Option<&str>) {
    let source = ctx.source;

    // Имя типа: поле name (type_identifier)
    let name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if name.is_empty() {
        return;
    }

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    // bases: для enum → "enum", для struct → None
    let bases = kind_hint.map(|s| s.to_string());

    let docstring = extract_doc_comment(node, source);
    let body = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body);

    ctx.classes.push(ParsedClass {
        name,
        line_start,
        line_end,
        bases,
        docstring,
        body,
        node_hash,
    });
}

/// Обработать trait_item → classes (bases = "trait")
fn visit_trait(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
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

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    let docstring = extract_doc_comment(node, source);
    let body = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body);

    ctx.classes.push(ParsedClass {
        name: name.clone(),
        line_start,
        line_end,
        bases: Some("trait".to_string()),
        docstring,
        body,
        node_hash,
    });

    // Обходим методы трейта
    if let Some(body_node) = node.child_by_field_name("body") {
        let mut cursor = body_node.walk();
        for child in body_node.children(&mut cursor) {
            if child.kind() == "function_item" {
                // Методы трейта с реализацией по умолчанию — qualified_name TypeName::method
                visit_function(child, ctx, Some(&name), current_func, depth);
            } else {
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
}

/// Обработать mod_item → classes (bases = "mod").
///
/// Модуль в Rust — такая же единица организации кода, как тип: без него
/// структура файла в выдаче неполная, `get_class` модуль не находит, а карта
/// файла выглядит исчерпывающей, не будучи такой (G-6). Объявление без тела
/// (`mod foo;`) тоже попадает в индекс — это факт состава, тело лежит в
/// соседнем файле и индексируется отдельно.
fn visit_mod(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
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

    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;

    let docstring = extract_doc_comment(node, source);
    let body = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body);

    ctx.classes.push(ParsedClass {
        name,
        line_start,
        line_end,
        bases: Some("mod".to_string()),
        docstring,
        body,
        node_hash,
    });

    // Содержимое модуля обходим как обычно: функции и типы внутри должны
    // попадать в индекс так же, как на верхнем уровне файла. Объемлющего
    // типа у них нет, поэтому impl_type сбрасывается.
    if let Some(body_node) = node.child_by_field_name("body") {
        let mut cursor = body_node.walk();
        for child in body_node.children(&mut cursor) {
            visit_node(child, ctx, None, current_func, body_node.kind(), depth + 1);
        }
    }
}

/// `extern crate core as c2;`
fn visit_extern_crate(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let text = |field| {
        node.child_by_field_name(field)
            .map(|n| node_text(n, ctx.source).to_string())
    };
    let (name, alias) = (text("name"), text("alias"));
    ctx.imports.push(ParsedImport {
        module: None,
        name,
        alias,
        line: node.start_position().row + 1,
        kind: "extern crate".to_string(),
    });
}

/// Обработать use_declaration: каждое имя из `use` — отдельный импорт
fn visit_use(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let line = node.start_position().row + 1;
    if let Some(argument) = node.child_by_field_name("argument") {
        collect_use(argument, line, "", 0, ctx);
    }
}

/// Рекурсивный обход `use`: группы раскрываются, `prefix` — путь перед группой
/// (`std::io` для `std::io::{Read, Write}`).
fn collect_use(
    node: tree_sitter::Node,
    line: usize,
    prefix: &str,
    depth: usize,
    ctx: &mut VisitContext,
) {
    if too_deep(depth) {
        return;
    }
    let source = ctx.source;
    let full_path = |path: Option<tree_sitter::Node>| match path.map(|n| node_text(n, source)) {
        None => prefix.to_string(),
        Some(path) if prefix.is_empty() => path.to_string(),
        // `io::{self}` — это сам `io`.
        Some("self") => prefix.to_string(),
        Some(path) => format!("{prefix}::{path}"),
    };
    let (path, alias) = match node.kind() {
        "scoped_use_list" => {
            let path = full_path(node.child_by_field_name("path"));
            if let Some(list) = node.child_by_field_name("list") {
                collect_use(list, line, &path, depth + 1, ctx);
            }
            return;
        }
        "use_list" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_use(child, line, prefix, depth + 1, ctx);
            }
            return;
        }
        "use_wildcard" => (format!("{}::*", full_path(node.named_child(0))), None),
        "use_as_clause" => (
            full_path(node.child_by_field_name("path")),
            node.child_by_field_name("alias")
                .map(|n| node_text(n, source).to_string()),
        ),
        "identifier" | "scoped_identifier" | "self" | "super" | "crate" | "metavariable" => {
            (full_path(Some(node)), None)
        }
        // Комментарии внутри группы и куски, которые грамматика не разобрала.
        _ => return,
    };
    let (module, name) = split_use_path(&path);
    ctx.imports.push(ParsedImport {
        module: (!module.is_empty()).then_some(module),
        name: Some(name),
        alias,
        line,
        kind: "use".to_string(),
    });
}

/// Разбить путь Rust на модуль и имя.
/// Например: "std::path::Path" → ("std::path", "Path")
///           "anyhow" → ("", "anyhow")
fn split_use_path(path: &str) -> (String, String) {
    if let Some(pos) = path.rfind("::") {
        (path[..pos].to_string(), path[pos + 2..].to_string())
    } else {
        ("".to_string(), path.to_string())
    }
}

/// Обработать call_expression: func(args)
fn visit_call_expr(node: tree_sitter::Node, ctx: &mut VisitContext, current_func: Option<&str>) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    // Callee: имя из поля function (`Self::f` → `f`, `a.b` → `b`)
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

/// Обработать method_call_expression: receiver.method(args)
fn visit_method_call(node: tree_sitter::Node, ctx: &mut VisitContext, current_func: Option<&str>) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    // Имя метода: поле name (field_identifier)
    let method_name = if let Some(name_node) = node.child_by_field_name("name") {
        node_text(name_node, source).to_string()
    } else {
        return;
    };

    // Получатель в имя не идёт: искать вызовы `.context(...)` по тексту
    // получателя всё равно нельзя, а сам получатель — если это вызов —
    // попадёт в граф своим узлом.
    let callee = method_name;

    let caller = current_func.unwrap_or("<module>").to_string();
    ctx.calls.push(ParsedCall {
        caller,
        callee,
        line,
    });
}

/// Слова языка, которые внутри макроса грамматика отдаёт обычным именем:
/// `for x in (0..3)`, `move (..)`. Остальные приходят своими узлами.
const MACRO_KEYWORDS: &[&str] = &["dyn", "else", "extern", "in", "move", "ref", "yield"];

/// Обойти токены макроса: `assert_eq!(f(), 1)`, `vec![f()]`.
///
/// Дерева выражений внутри макроса нет, поэтому вызов узнаём по записи: имя, за
/// которым сразу идут круглые скобки. Похожее на вызов, но не вызов:
/// - `matches!(v, Some(x))` — образец неотличим от конструктора, поэтому имена с
///   заглавной буквы пропускаем;
/// - `fn name(..)` и `macro_rules! name (..)` — объявления;
/// - `#name(..)` — подстановка в `quote!`;
/// - `#[cfg(any(..))]` — атрибут.
fn visit_macro_tokens(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    impl_type: Option<&str>,
    current_func: Option<&str>,
    depth: usize,
) {
    let source = ctx.source;
    let mut cursor = node.walk();
    let tokens: Vec<_> = node.children(&mut cursor).collect();
    // `default`, `union` и `gen` — слова языка только в объявлениях и блоках, а
    // `T::default()`, `a.union(b)` и `rng.gen()` — вызовы.
    let is_name = |n: tree_sitter::Node| {
        matches!(n.kind(), "default" | "union" | "gen")
            || (n.kind() == "identifier" && !MACRO_KEYWORDS.contains(&node_text(n, source)))
    };
    let kind_before = |i: usize, back: usize| i.checked_sub(back).map(|j| tokens[j].kind());

    for (i, &token) in tokens.iter().enumerate() {
        if token.kind() == "token_tree" {
            let is_attribute = node_text(token, source).starts_with('[')
                && (kind_before(i, 1) == Some("#")
                    || (kind_before(i, 1) == Some("!") && kind_before(i, 2) == Some("#")));
            if !is_attribute {
                visit_node(token, ctx, impl_type, current_func, node.kind(), depth + 1);
            }
            continue;
        }
        // Повторение в теле `macro_rules!`: `$( f($x); )*`
        if token.kind() == "token_repetition" {
            visit_macro_tokens(token, ctx, impl_type, current_func, depth + 1);
            continue;
        }

        let has_args = tokens
            .get(i + 1)
            .is_some_and(|n| n.kind() == "token_tree" && node_text(*n, source).starts_with('('));
        let text = node_text(token, source);
        if !has_args || !is_name(token) || text.starts_with(char::is_uppercase) {
            continue;
        }
        let is_declaration = kind_before(i, 1) == Some("fn")
            || (kind_before(i, 1) == Some("!") && i >= 2 && is_name(tokens[i - 2]));
        let is_substitution = kind_before(i, 1) == Some("#");
        if is_declaration || is_substitution {
            continue;
        }
        ctx.calls.push(ParsedCall {
            caller: current_func.unwrap_or("<module>").to_string(),
            callee: text.to_string(),
            line: token.start_position().row + 1,
        });
    }
}

/// Обработать static_item и const_item → variables
fn visit_static_const(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    // Имя: поле name (identifier)
    let name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if name.is_empty() {
        return;
    }

    // Значение: поле value
    let value = node.child_by_field_name("value").map(|n| {
        let text = node_text(n, source);
        if text.chars().count() > 200 {
            text.chars().take(200).collect()
        } else {
            text.to_string()
        }
    });

    ctx.variables.push(ParsedVariable { name, value, line });
}

/// Обработать let_declaration на уровне модуля (редкий случай)
fn visit_let_decl(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    // Паттерн: поле pattern
    let name = node
        .child_by_field_name("pattern")
        .map(|n| node_text(n, source).to_string())
        .unwrap_or_default();

    if name.is_empty() {
        return;
    }

    // Значение: поле value
    let value = node.child_by_field_name("value").map(|n| {
        let text = node_text(n, source);
        if text.chars().count() > 200 {
            text.chars().take(200).collect()
        } else {
            text.to_string()
        }
    });

    ctx.variables.push(ParsedVariable { name, value, line });
}

/// Главная функция парсинга Rust-файла
fn parse_rust(source: &str) -> Result<ParseResult> {
    let mut ts_parser = tree_sitter::Parser::new();
    ts_parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .map_err(|e| anyhow!("Ошибка установки языка tree-sitter-rust: {}", e))?;

    // Дедлайн разбора — страховка от нелинейной деградации tree-sitter на
    // патологическом вводе (минифицированные и сгенерированные файлы).
    #[allow(deprecated)]
    ts_parser.set_timeout_micros(PARSE_TIMEOUT_MS * 1000);

    let tree = ts_parser
        .parse(source, None)
        .ok_or_else(|| anyhow!("tree-sitter не смог распарсить Rust-файл"))?;

    let root = tree.root_node();
    let source_bytes = source.as_bytes();

    // Количество строк
    let lines_total = source.lines().count();

    // Обход AST
    let mut ctx = VisitContext::new(source_bytes);
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        visit_node(child, &mut ctx, None, None, "source_file", 0);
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
    fn test_parse_rust_function() {
        let parser = RustParser::new();
        let source = r#"
/// Вычислить сумму
fn add(a: i32, b: i32) -> i32 {
    a + b
}
"#;
        let result = parser.parse(source, "test.rs").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "add");
        assert!(result.functions[0].docstring.is_some());
    }

    #[test]
    fn test_parse_rust_struct_and_impl() {
        let parser = RustParser::new();
        let source = r#"
pub struct Storage {
    conn: Connection,
}

impl Storage {
    pub fn new() -> Self {
        Self { conn: Connection::open_in_memory().unwrap() }
    }

    pub fn get_stats(&self) -> Result<Stats> {
        todo!()
    }
}
"#;
        let result = parser.parse(source, "test.rs").unwrap();
        assert!(result.classes.iter().any(|c| c.name == "Storage"));
        assert!(result.functions.len() >= 2);
        // Методы имеют qualified_name
        assert!(result
            .functions
            .iter()
            .any(|f| f.qualified_name == Some("Storage::new".to_string())));
    }

    #[test]
    fn test_parse_rust_use() {
        let parser = RustParser::new();
        let source = r#"
use std::path::Path;
use crate::storage::Storage;
use anyhow::Result;
"#;
        let result = parser.parse(source, "test.rs").unwrap();
        assert!(result.imports.len() >= 3);
    }

    /// Группа, псевдоним и `*` в `use` раскладываются на отдельные импорты.
    #[test]
    fn test_parse_rust_use_groups_aliases_and_globs() {
        let imports = |source: &str| -> Vec<(String, String, String)> {
            let text = |v: &Option<String>| v.clone().unwrap_or_default();
            RustParser::new()
                .parse(source, "test.rs")
                .unwrap()
                .imports
                .iter()
                .map(|i| (text(&i.module), text(&i.name), text(&i.alias)))
                .collect()
        };
        for (source, expected) in [
            (
                "use std::{fs, io::{self, Read as R}};",
                &[
                    ("std", "fs", ""),
                    ("std", "io", ""),
                    ("std::io", "Read", "R"),
                ][..],
            ),
            (
                "pub use std::collections::{\n    HashMap, // карта\n    HashSet,\n};",
                &[
                    ("std::collections", "HashMap", ""),
                    ("std::collections", "HashSet", ""),
                ],
            ),
            ("use a::b as c;", &[("a", "b", "c")]),
            ("use foo as bar;", &[("", "foo", "bar")]),
            ("use a::d::*;", &[("a::d", "*", "")]),
            (
                "use a::{b::{c1, d1}, *};",
                &[("a::b", "c1", ""), ("a::b", "d1", ""), ("a", "*", "")],
            ),
            ("use {a::b, c};", &[("a", "b", ""), ("", "c", "")]),
            ("use a::b::{self as x};", &[("a", "b", "x")]),
            // Прежние формы не меняются.
            ("use serde;", &[("", "serde", "")]),
            ("use crate::x::Y;", &[("crate::x", "Y", "")]),
            ("use ::abs::p;", &[("::abs", "p", "")]),
        ] {
            let expected: Vec<_> = expected
                .iter()
                .map(|(m, n, a)| (m.to_string(), n.to_string(), a.to_string()))
                .collect();
            assert_eq!(imports(source), expected, "{source}");
        }
    }

    /// В граф вызовов идут ИМЕНА функций, а не текст выражения. Прежде
    /// callee склеивался из текста узла: `Self::compress(&x)\n.context` —
    /// такое ребро поиск по имени не находил никогда.
    #[test]
    fn test_parse_rust_calls_are_plain_names() {
        let parser = RustParser::new();
        let source = r#"
fn run(&self, x: &str) -> Result<()> {
    let blob = Self::compress(x)
        .context("compress")?;
    Storage::open_file(&self.path)?;
    self.registry.lookup(x).unwrap();
    (self.callback)();
    Ok(())
}
"#;
        let result = parser.parse(source, "test.rs").unwrap();
        let names: Vec<&str> = result.calls.iter().map(|c| c.callee.as_str()).collect();

        for expected in ["compress", "context", "open_file", "lookup", "unwrap"] {
            assert!(names.contains(&expected), "{expected} не найден: {names:?}");
        }
        assert!(
            !names
                .iter()
                .any(|n| n.contains('(') || n.contains('\n') || n.contains("::")),
            "в callee попал текст выражения: {names:?}"
        );
    }

    #[test]
    fn test_parse_rust_async() {
        let parser = RustParser::new();
        let source = r#"
async fn fetch_data(url: &str) -> Result<String> {
    let resp = reqwest::get(url).await?;
    Ok(resp.text().await?)
}
"#;
        let result = parser.parse(source, "test.rs").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert!(result.functions[0].is_async);
    }

    #[test]
    fn test_parse_rust_enum_and_trait() {
        let parser = RustParser::new();
        let source = r#"
pub enum FileCategory {
    Code(String),
    Text,
    Binary,
}

pub trait LanguageParser: Send + Sync {
    fn language_name(&self) -> &str;
    fn parse(&self, source: &str) -> Result<()>;
}
"#;
        let result = parser.parse(source, "test.rs").unwrap();
        assert!(result.classes.iter().any(|c| c.name == "FileCategory"));
        assert!(result.classes.iter().any(|c| c.name == "LanguageParser"));
    }

    /// G-6: модуль — единица организации кода наравне с типом, и он обязан
    /// попадать в индекс. Проверяем оба вида: с телом и объявление без тела.
    #[test]
    fn test_parse_rust_mod() {
        let parser = RustParser::new();
        let source = r#"
pub mod storage;

mod helpers {
    pub fn helper() -> u32 {
        42
    }

    pub struct Inner {
        pub field: u32,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn works() {}
}
"#;
        let result = parser.parse(source, "test.rs").unwrap();

        let mods: Vec<&str> = result
            .classes
            .iter()
            .filter(|c| c.bases.as_deref() == Some("mod"))
            .map(|c| c.name.as_str())
            .collect();
        assert!(mods.contains(&"storage"), "объявление без тела: {mods:?}");
        assert!(mods.contains(&"helpers"), "модуль с телом: {mods:?}");
        assert!(mods.contains(&"tests"), "модуль тестов: {mods:?}");

        // Содержимое модуля по-прежнему разбирается: функция и тип внутри
        // должны быть в индексе, иначе правка сузила бы выдачу.
        assert!(
            result.functions.iter().any(|f| f.name == "helper"),
            "функция внутри модуля потерялась"
        );
        assert!(
            result.classes.iter().any(|c| c.name == "Inner"),
            "тип внутри модуля потерялся"
        );
    }

    #[test]
    fn test_parse_rust_const_static() {
        let parser = RustParser::new();
        let source = r#"
const MAX_SIZE: usize = 1024;
static COUNTER: AtomicU64 = AtomicU64::new(0);
"#;
        let result = parser.parse(source, "test.rs").unwrap();
        assert!(result.variables.len() >= 2);
        assert!(result.variables.iter().any(|v| v.name == "MAX_SIZE"));
    }

    /// Вызовы внутри макросов, `static` и `const` попадают в граф.
    #[test]
    fn test_parse_rust_calls_in_macros_and_statics() {
        let parser = RustParser::new();
        let source = r#"
static A: L = L::new(|| inStatic());
const B: usize = inConst();
fn m() {
    assert_eq!(inAssert(), 1);
    println!("{}", self.obj.inPrint(vec![inNested(1)]));
    assert!(!inNegated(x) && Config::default() == y);
    assert!(a.union(b) == rng.gen());
}
"#;
        let result = parser.parse(source, "test.rs").unwrap();
        let calls: Vec<(&str, &str)> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                ("<module>", "new"),
                ("<module>", "inStatic"),
                ("<module>", "inConst"),
                ("m", "inAssert"),
                ("m", "inPrint"),
                ("m", "inNested"),
                ("m", "inNegated"),
                ("m", "default"),
                ("m", "union"),
                ("m", "gen"),
            ]
        );
    }

    /// Внутри макроса имя перед скобками — не всегда вызов: образцы, слова
    /// языка, объявления, вложенные макросы и атрибуты в граф не идут.
    #[test]
    fn test_parse_rust_macro_tokens_that_are_not_calls() {
        let parser = RustParser::new();
        let source = r#"
#[cfg(any(all(test), not(unix)))]
fn m() {
    matches!(v, Some(x) | Kind::Other(y));
    outer!(inner!(1), nested![2]);
    each! { for x in (0..3) { if (x) { return (x); } } match (x) { _ => {} } }
    quote!(#func(#arg));
    define! {
        #[cfg(any(feature))]
        fn declared(x: u8) {}
        macro_rules! generated (() => {});
    }
}
"#;
        let result = parser.parse(source, "test.rs").unwrap();
        assert!(result.calls.is_empty(), "лишние вызовы: {:?}", result.calls);
    }

    /// Внешний крейт — тоже импорт.
    #[test]
    fn test_parse_rust_extern_crate() {
        let imports: Vec<_> = RustParser::new()
            .parse("extern crate alloc;\nextern crate core as c2;\n", "a")
            .unwrap()
            .imports
            .iter()
            .map(|i| {
                let text = |v: &Option<String>| v.clone().unwrap_or_default();
                (text(&i.module), text(&i.name), text(&i.alias))
            })
            .collect();
        let expected = [("", "alloc", ""), ("", "core", "c2")];
        let expected: Vec<_> = expected
            .iter()
            .map(|(m, n, a)| (m.to_string(), n.to_string(), a.to_string()))
            .collect();
        assert_eq!(imports, expected);
    }

    /// `union` — тип, как `struct`.
    #[test]
    fn test_parse_rust_union() {
        let parsed = RustParser::new()
            .parse("/// Биты\nunion Bits { i: u32, f: f32 }\n", "a.rs")
            .unwrap();
        assert_eq!(parsed.classes.len(), 1);
        assert_eq!(parsed.classes[0].name, "Bits");
    }
}
