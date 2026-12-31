use std::collections::HashSet;
use std::hash::Hash;

use anyhow::{anyhow, Result};

use super::callee::callee_name;
use super::types::too_deep;
use super::types::PARSE_TIMEOUT_MS;
use super::types::{
    sha256_hex, ParseResult, ParsedCall, ParsedClass, ParsedFunction, ParsedImport, ParsedVariable,
};
use super::LanguageParser;

/// Парсер C#-файлов на основе tree-sitter (грамматика `tree-sitter-c-sharp`).
///
/// Классами считаем class/interface/struct/enum/record — всё, что образует
/// именованный контейнер с телом. Пространства имён (`namespace`) отдельными
/// сущностями не записываем, только рекурсивно спускаемся внутрь.
pub struct CSharpParser;

impl Default for CSharpParser {
    fn default() -> Self {
        Self::new()
    }
}

impl CSharpParser {
    pub fn new() -> Self {
        CSharpParser
    }
}

impl LanguageParser for CSharpParser {
    fn language_name(&self) -> &str {
        "csharp"
    }

    fn file_extensions(&self) -> &[&str] {
        &["cs"]
    }

    fn parse(&self, source: &str, _file_path: &str) -> Result<ParseResult> {
        parse_csharp(source)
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

/// Извлечь XML-документацию (`/// ...`), стоящую непосредственно перед объявлением.
/// Комментарии идут отдельными строками-узлами — собираем подряд идущие вверх.
fn extract_doc(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = node.prev_sibling();
    while let Some(n) = cur {
        if n.kind() != "comment" {
            break;
        }
        let text = node_text(n, source);
        if !text.starts_with("///") && !text.starts_with("/**") {
            break;
        }
        lines.push(text.to_string());
        cur = n.prev_sibling();
    }
    if lines.is_empty() {
        None
    } else {
        lines.reverse();
        Some(lines.join("\n"))
    }
}

/// Есть ли среди модификаторов объявления `async`
fn has_async_modifier(node: tree_sitter::Node, source: &[u8]) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "modifier" && node_text(child, source) == "async" {
            return true;
        }
    }
    false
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
/// - `class_name` — имя класса-контейнера (если функция является методом)
/// - `current_func` — имя ближайшей функции-контейнера (caller у вызовов)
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
        "method_declaration"
        | "constructor_declaration"
        | "destructor_declaration"
        | "local_function_statement" => {
            visit_function(node, ctx, class_name, depth);
        }
        "class_declaration"
        | "interface_declaration"
        | "struct_declaration"
        | "enum_declaration"
        | "record_declaration" => {
            visit_class(node, ctx, depth);
        }
        "using_directive" => {
            visit_using(node, ctx);
        }
        "delegate_declaration" => {
            push_delegate(node, ctx);
        }
        "field_declaration" | "event_field_declaration" => {
            visit_field(node, ctx);
            // В инициализаторе бывают вызовы и лямбды.
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, depth + 1);
            }
        }
        "invocation_expression" => {
            visit_call(node, ctx, current_func);
            // Аргументы и цепочки вызовов могут содержать вложенные вызовы
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, depth + 1);
            }
        }
        _ => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, class_name, current_func, depth + 1);
            }
        }
    }
}

/// Обработать method_declaration / constructor_declaration / local_function_statement
fn visit_function(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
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

    // Тип результата: у методов — поле "returns", у локальных функций — "type"
    let return_type = node
        .child_by_field_name("returns")
        .or_else(|| node.child_by_field_name("type"))
        .map(|n| node_text(n, source).to_string());

    let body_node = node.child_by_field_name("body");
    let docstring = extract_doc(node, source);
    let is_async = has_async_modifier(node, source);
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

    // `: base(Load())` у конструктора стоит вне тела.
    visit_part(
        node,
        "constructor_initializer",
        ctx,
        class_name,
        Some(&name),
        depth,
    );

    if let Some(body_node) = body_node {
        let mut cursor = body_node.walk();
        for child in body_node.children(&mut cursor) {
            visit_node(child, ctx, class_name, Some(&name), depth + 1);
        }
    }
}

/// Обработать class/interface/struct/enum/record
fn visit_class(node: tree_sitter::Node, ctx: &mut VisitContext, depth: usize) {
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

    // Базовые типы и интерфейсы — единый base_list (`: Base, IFoo`)
    let bases = find_child_by_kind(node, "base_list").map(|n| node_text(n, source).to_string());

    let docstring = extract_doc(node, source);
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

    // Аргументы базового типа: `record Point(int x) : Base(Load(x))`.
    visit_part(node, "base_list", ctx, Some(&name), None, depth);

    if let Some(body_node) = node.child_by_field_name("body") {
        let mut cursor = body_node.walk();
        for child in body_node.children(&mut cursor) {
            visit_node(child, ctx, Some(&name), None, depth + 1);
        }
    }
}

/// Обойти часть объявления вне тела, если она есть.
/// Отдельно от обхода самой функции: её кадр повторяется на каждом уровне вложенности.
fn visit_part(
    node: tree_sitter::Node,
    kind: &str,
    ctx: &mut VisitContext,
    class_name: Option<&str>,
    current_func: Option<&str>,
    depth: usize,
) {
    if let Some(part) = find_child_by_kind(node, kind) {
        visit_node(part, ctx, class_name, current_func, depth + 1);
    }
}

/// `delegate int Handler(int a);` объявляет тип.
fn push_delegate(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;
    let Some(name) = node.child_by_field_name("name") else {
        return;
    };
    let body = node_text(node, source).to_string();
    ctx.classes.push(ParsedClass {
        name: node_text(name, source).to_string(),
        line_start: node.start_position().row + 1,
        line_end: node.end_position().row + 1,
        bases: Some("delegate".to_string()),
        docstring: extract_doc(node, source),
        node_hash: sha256_hex(&body),
        body,
    });
}

/// Обработать using_directive (`using System.Text;`, `using X = Foo.Bar;`)
fn visit_using(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    // Псевдоним задаётся полем "name" (только у формы `using X = ...`)
    let alias_node = node.child_by_field_name("name");
    let alias = alias_node.map(|n| node_text(n, source).to_string());

    // Сам импортируемый путь — последний именованный дочерний узел (не псевдоним)
    let mut module: Option<String> = None;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.is_named()
            && child.kind() != "comment"
            && Some(child.id()) != alias_node.map(|n| n.id())
        {
            module = Some(node_text(child, source).to_string());
        }
    }

    ctx.imports.push(ParsedImport {
        module,
        name: None,
        alias,
        line,
        kind: "using".to_string(),
    });
}

/// Обработать field_declaration — поля класса как «переменные»
fn visit_field(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    let decl = match find_child_by_kind(node, "variable_declaration") {
        Some(d) => d,
        None => return,
    };

    let mut cursor = decl.walk();
    for child in decl.children(&mut cursor) {
        if child.kind() != "variable_declarator" {
            continue;
        }
        let name_node = match child.child_by_field_name("name") {
            Some(n) => n,
            None => continue,
        };
        let name = node_text(name_node, source).to_string();

        // Значение инициализации — последний именованный узел, если это не само имя
        let value = child
            .named_child(child.named_child_count().saturating_sub(1))
            .filter(|n| n.id() != name_node.id())
            .map(|n| truncate(node_text(n, source)));

        ctx.variables.push(ParsedVariable { name, value, line });
    }
}

/// Обрезать значение до 200 символов (значения бывают многострочными)
fn truncate(text: &str) -> String {
    if text.chars().count() > 200 {
        text.chars().take(200).collect()
    } else {
        text.to_string()
    }
}

/// Обработать invocation_expression
fn visit_call(node: tree_sitter::Node, ctx: &mut VisitContext, current_func: Option<&str>) {
    let source = ctx.source;
    let line = node.start_position().row + 1;

    let func_node = match node.child_by_field_name("function") {
        Some(n) => n,
        None => return,
    };

    // Для `obj.Method()` берём только имя метода, для `Method()` — сам идентификатор
    let callee = match callee_name(func_node, source) {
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

/// Сколько веток одного условия разбирать порознь: каждая — ещё один разбор файла.
const MAX_BRANCHES: usize = 4;

/// Разобрать `text` — `source` со скрытыми местами. Второе значение: в тексте есть
/// синтаксическая ошибка.
fn visit_text<'a>(
    ts_parser: &mut tree_sitter::Parser,
    source: &'a str,
    text: &[u8],
) -> Result<(VisitContext<'a>, bool)> {
    let tree = ts_parser
        .parse(text, None)
        .ok_or_else(|| anyhow!("tree-sitter не смог распарсить файл"))?;
    let root = tree.root_node();
    let mut ctx = VisitContext::new(source.as_bytes());
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        visit_node(child, &mut ctx, None, None, 0);
    }
    Ok((ctx, root.has_error()))
}

/// Директива условной компиляции в строке: 0 — `#if`, 1 — новая ветка, 2 — `#endif`.
fn conditional_directive(line: &str) -> Option<usize> {
    let line = line.trim_start();
    [&["#if"][..], &["#elif", "#else"], &["#endif"]]
        .iter()
        .position(|names| names.iter().any(|name| line.starts_with(name)))
}

/// Число веток у каждого `#if` в порядке открытия. Второе значение: какая-то ветка — не
/// целые объявления, скобки в ней не сходятся либо последняя строка не закончена.
fn conditional_branches(source: &str) -> (Vec<usize>, bool) {
    let (mut branches, mut torn) = (Vec::new(), false);
    // У открытых условий: номер, разность скобок и последний знак текущей ветки.
    let mut open: Vec<(usize, i32, u8)> = Vec::new();
    for line in source.lines() {
        let directive = conditional_directive(line);
        if directive == Some(0) {
            open.push((branches.len(), 0, b';'));
            branches.push(1);
            continue;
        }
        let Some((at, balance, last)) = open.last_mut() else {
            continue;
        };
        if directive.is_some() {
            torn |= *balance != 0 || !b";}]".contains(last);
            (*balance, *last) = (0, b';');
        }
        match directive {
            Some(1) => branches[*at] += 1,
            Some(_) => {
                open.pop();
            }
            None if line.trim_start().starts_with('#') => {}
            None => {
                let code = line.split("//").next().unwrap_or_default().trim();
                for byte in code.bytes() {
                    *balance += i32::from(b"([{".contains(&byte));
                    *balance -= i32::from(b")]}".contains(&byte));
                }
                *last = *code.as_bytes().last().unwrap_or(last);
            }
        }
    }
    (branches, torn)
}

/// Текст, где от каждого `#if` осталась ветка `kept`, а если их меньше — последняя.
/// Директивы и прочие ветки закрыты пробелами: смещения и номера строк прежние.
fn one_branch(source: &str, branches: &[usize], kept: usize) -> Vec<u8> {
    let mut text = source.as_bytes().to_vec();
    // У открытых условий: текущая ветка и та, что остаётся.
    let mut open: Vec<(usize, usize)> = Vec::new();
    let (mut start, mut seen) = (0, 0);
    for line in source.split_inclusive('\n') {
        let directive = conditional_directive(line);
        match directive {
            Some(0) => {
                open.push((0, kept.min(branches[seen] - 1)));
                seen += 1;
            }
            Some(1) => {
                if let Some((now, _)) = open.last_mut() {
                    *now += 1;
                }
            }
            Some(_) => {
                open.pop();
            }
            None => {}
        }
        let end = start + line.len();
        if directive.is_some() || open.iter().any(|(now, kept)| now != kept) {
            for byte in &mut text[start..end] {
                if !matches!(byte, b'\r' | b'\n') {
                    *byte = b' ';
                }
            }
        }
        start = end;
    }
    text
}

/// Сложить разборы веток: общее объявление остаётся одно, порядок — по строкам.
fn merge_branches(parts: Vec<VisitContext>) -> Option<VisitContext> {
    fn extend<T, K: Eq + Hash>(all: &mut Vec<T>, more: Vec<T>, key: impl Fn(&T) -> K) {
        let known: HashSet<K> = all.iter().map(&key).collect();
        all.extend(more.into_iter().filter(|item| !known.contains(&key(item))));
    }
    let mut parts = parts.into_iter();
    let mut all = parts.next()?;
    for part in parts {
        extend(&mut all.functions, part.functions, |f| {
            (f.name.clone(), f.line_start)
        });
        extend(&mut all.classes, part.classes, |c| {
            (c.name.clone(), c.line_start)
        });
        extend(&mut all.imports, part.imports, |i| {
            (i.module.clone(), i.line)
        });
        extend(&mut all.calls, part.calls, |c| {
            (c.caller.clone(), c.callee.clone(), c.line)
        });
        extend(&mut all.variables, part.variables, |v| {
            (v.name.clone(), v.line)
        });
    }
    all.functions.sort_by_key(|f| f.line_start);
    all.classes.sort_by_key(|c| c.line_start);
    all.imports.sort_by_key(|i| i.line);
    all.calls.sort_by_key(|c| c.line);
    all.variables.sort_by_key(|v| v.line);
    Some(all)
}

/// Главная функция парсинга C#-файла
fn parse_csharp(source: &str) -> Result<ParseResult> {
    let mut ts_parser = tree_sitter::Parser::new();
    ts_parser
        .set_language(&tree_sitter_c_sharp::LANGUAGE.into())
        .map_err(|e| anyhow!("Ошибка установки языка tree-sitter-c-sharp: {}", e))?;

    // Дедлайн разбора — страховка от нелинейной деградации tree-sitter на
    // патологическом вводе (минифицированные и сгенерированные файлы).
    #[allow(deprecated)]
    ts_parser.set_timeout_micros(PARSE_TIMEOUT_MS * 1000);

    let lines_total = source.lines().count();

    let (mut ctx, broken) = visit_text(&mut ts_parser, source, source.as_bytes())?;
    // Файл без ошибок разбора не просматривается второй раз.
    let (branches, torn) = if broken {
        conditional_branches(source)
    } else {
        (Vec::new(), false)
    };
    let most = branches.iter().copied().max().unwrap_or(1);
    // Два заголовка одного блока в `#if` и `#else` открывают скобку дважды, а
    // закрывается она один раз. Ветки такого файла разбираются порознь. Целые ветки
    // грамматика понимает сама, ошибка тогда в другом месте.
    if torn && most <= MAX_BRANCHES {
        let mut parts = Vec::new();
        for kept in 0..most {
            let text = one_branch(source, &branches, kept);
            let (part, broken) = visit_text(&mut ts_parser, source, &text)?;
            if broken {
                parts.clear();
                break;
            }
            parts.push(part);
        }
        if let Some(whole) = merge_branches(parts) {
            ctx = whole;
        }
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
    fn test_parse_class_with_methods() {
        let parser = CSharpParser::new();
        let source = r#"
namespace App.Core
{
    /// <summary>Сервис заказов.</summary>
    public class OrderService : BaseService, IOrderService
    {
        public int Total { get; set; }

        public OrderService(IRepo repo) { _repo = repo; }

        public async Task<int> CalculateAsync(int id)
        {
            var order = _repo.Find(id);
            return Sum(order);
        }
    }
}
"#;
        let result = parser.parse(source, "test.cs").unwrap();
        assert_eq!(result.classes.len(), 1);
        assert_eq!(result.classes[0].name, "OrderService");
        assert!(result.classes[0].docstring.is_some());
        assert!(result.classes[0]
            .bases
            .as_deref()
            .unwrap()
            .contains("IOrderService"));

        assert!(result
            .functions
            .iter()
            .any(|f| f.name == "CalculateAsync" && f.is_async));
        assert!(result
            .functions
            .iter()
            .any(|f| f.qualified_name.as_deref() == Some("OrderService.OrderService")));
    }

    /// Заголовок метода в `#if` и в `#else`: класс и оба метода на месте, вызовы общего
    /// тела записаны за обоими.
    #[test]
    fn test_parse_headers_in_conditional_branches() {
        let parser = CSharpParser::new();
        let source = r#"
class Store {
#if NET8
  void Load(int id) {
#else
  void LoadOld(long id) {
#endif
    Open();
  }
  void Close() { Free(); }
}
class Next { void Run() { Step(); } }
"#;
        let result = parser.parse(source, "a.cs").unwrap();
        let classes: Vec<_> = result
            .classes
            .iter()
            .map(|c| (c.name.as_str(), c.line_start, c.line_end))
            .collect();
        assert_eq!(classes, [("Store", 2, 11), ("Next", 12, 12)]);
        let functions: Vec<_> = result
            .functions
            .iter()
            .map(|f| {
                (
                    f.qualified_name.as_deref().unwrap(),
                    f.line_start,
                    f.line_end,
                )
            })
            .collect();
        assert_eq!(
            functions,
            [
                ("Store.Load", 4, 9),
                ("Store.LoadOld", 6, 9),
                ("Store.Close", 10, 10),
                ("Next.Run", 12, 12),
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
                ("Load", "Open"),
                ("LoadOld", "Open"),
                ("Close", "Free"),
                ("Run", "Step"),
            ]
        );
    }

    /// Часть заголовка под `#if` без второй ветки тоже не прячет класс.
    #[test]
    fn test_parse_part_of_a_header_in_a_condition() {
        let source = "class A : B\n#if NET\n  , IC\n#endif\n{\n  void F() { G(); }\n}\n";
        let result = CSharpParser::new().parse(source, "a.cs").unwrap();
        assert_eq!(result.classes.len(), 1);
        let names: Vec<_> = result
            .functions
            .iter()
            .map(|f| f.qualified_name.as_deref().unwrap())
            .collect();
        assert_eq!(names, ["A.F"]);
    }

    /// Ветки, которые разбираются целиком, видны все, как и раньше, а вложенное условие
    /// принадлежит своей ветке.
    #[test]
    fn test_conditional_text_keeps_one_branch() {
        let source =
            "#if A\r\na\r\n#if B\r\nb\r\n#endif\r\n#elif C\r\nc\r\n#else\r\nd\r\n#endif\r\ne\r\n";
        let (branches, torn) = conditional_branches(source);
        assert_eq!((branches.as_slice(), torn), ([3, 1].as_slice(), true));
        for (kept, expected) in [(0, "abe"), (1, "ce"), (2, "de"), (3, "de")] {
            let text = String::from_utf8(one_branch(source, &branches, kept)).unwrap();
            assert_eq!(text.len(), source.len());
            assert_eq!(text.split_whitespace().collect::<String>(), expected);
        }
        let source =
            "class A {\n#if X\n#region R\n  void F() {} // f\n#else\n  void G() {}\n#endif\n}\n";
        assert_eq!(conditional_branches(source), (vec![2], false));
        for part in [", IB", "void H()", "if (a) { G();", "} H();"] {
            let source = format!("#if X\n{part}\n#endif\n");
            assert_eq!(conditional_branches(&source), (vec![1], true), "{part}");
        }
        let result = CSharpParser::new().parse(source, "a.cs").unwrap();
        let names: Vec<_> = result.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["F", "G"]);
    }

    #[test]
    fn test_parse_calls() {
        let parser = CSharpParser::new();
        let source = r#"
class C {
    void Run() {
        Helper.Log("x");
        Process();
    }
}
"#;
        let result = parser.parse(source, "test.cs").unwrap();
        assert!(result
            .calls
            .iter()
            .any(|c| c.callee == "Log" && c.caller == "Run"));
        assert!(result.calls.iter().any(|c| c.callee == "Process"));
    }

    #[test]
    fn test_parse_usings() {
        let parser = CSharpParser::new();
        let source = r#"
using System.Text;
using Alias = Foo.Bar;
"#;
        let result = parser.parse(source, "test.cs").unwrap();
        assert!(result
            .imports
            .iter()
            .any(|i| i.module.as_deref() == Some("System.Text")));
        assert!(result
            .imports
            .iter()
            .any(|i| i.alias.as_deref() == Some("Alias")));
    }

    #[test]
    fn test_parse_interface_struct_enum() {
        let parser = CSharpParser::new();
        let source = r#"
interface IFoo { void Do(); }
struct Point { public int X; }
enum Color { Red, Green }
"#;
        let result = parser.parse(source, "test.cs").unwrap();
        assert!(result.classes.iter().any(|c| c.name == "IFoo"));
        assert!(result.classes.iter().any(|c| c.name == "Point"));
        assert!(result.classes.iter().any(|c| c.name == "Color"));
        assert!(result.variables.iter().any(|v| v.name == "X"));
    }

    /// Комментарий внутри `using` не становится именем модуля.
    #[test]
    fn test_parse_using_with_comment() {
        let parser = CSharpParser::new();
        let source = "using System /* c */;\nusing Alias = Foo.Bar /* d */;\n";
        let result = parser.parse(source, "test.cs").unwrap();
        let imports: Vec<(Option<&str>, Option<&str>)> = result
            .imports
            .iter()
            .map(|i| (i.module.as_deref(), i.alias.as_deref()))
            .collect();
        assert_eq!(
            imports,
            [(Some("System"), None), (Some("Foo.Bar"), Some("Alias"))]
        );
    }

    /// Вызовы в инициализаторе поля попадают в граф (#248).
    #[test]
    fn test_parse_field_initializer_calls() {
        let parser = CSharpParser::new();
        let source = r#"
class G {
    int size = Load(), rest = Other(Load());
    static readonly Action Task = () => Run();
}
"#;
        let result = parser.parse(source, "G.cs").unwrap();
        let calls: Vec<_> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                ("<module>", "Load"),
                ("<module>", "Other"),
                ("<module>", "Load"),
                ("<module>", "Run"),
            ]
        );
        let variables: Vec<_> = result.variables.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(variables, ["size", "rest", "Task"]);
    }

    /// Вызовы вне тел методов: `: base(…)` конструктора и базовый тип записи (#248).
    #[test]
    fn calls_in_base_arguments_are_kept() {
        let source = "class G : B {\n    G(int a) : base(Check(a)) { Init(); }\n    \
                      G() : this(Load()) { }\n}\nrecord P(int X) : Q(Wrap(X));\n";
        let result = CSharpParser::new().parse(source, "G.cs").unwrap();
        let calls: Vec<_> = result
            .calls
            .iter()
            .map(|c| (c.caller.as_str(), c.callee.as_str(), c.line))
            .collect();
        assert_eq!(
            calls,
            [
                ("G", "Check", 2),
                ("G", "Init", 2),
                ("G", "Load", 3),
                ("<module>", "Wrap", 5),
            ]
        );
    }
}
