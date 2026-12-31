use anyhow::{anyhow, Result};

use super::callee::is_plain_qualifier;
use super::types::too_deep;
use super::types::{
    empty_parse_result, looks_binary, sha256_hex, ParseIncomplete, ParseResult, ParsedCall,
    ParsedFunction, ParsedVariable, PARSE_STOPPED_BY_CLOCK, PARSE_STOPPED_BY_CPU,
};
use super::LanguageParser;
use unicode_normalization::UnicodeNormalization;

/// Метка вызова метода у результата выражения. Такой вызов нельзя
/// адресовать по одному имени метода.
pub const RESULT_CALL_PREFIX: &str = "().";

/// Вызов исходного метода из перехватчика `&Вместо`: `ПродолжитьВызов` или
/// `ProceedWithCall` в любом регистре.
pub fn is_proceed_call(callee: &str) -> bool {
    let key = callee.nfc().collect::<String>().to_lowercase();
    matches!(key.as_str(), "продолжитьвызов" | "proceedwithcall")
}

/// Парсер BSL-файлов (1С:Предприятие / OneScript) на основе tree-sitter-bsl
pub struct BslParser;

impl Default for BslParser {
    fn default() -> Self {
        Self::new()
    }
}

impl BslParser {
    pub fn new() -> Self {
        BslParser
    }
}

impl LanguageParser for BslParser {
    fn language_name(&self) -> &str {
        "bsl"
    }

    fn file_extensions(&self) -> &[&str] {
        &["bsl", "os"]
    }

    fn parse(&self, source: &str, _file_path: &str) -> Result<ParseResult> {
        parse_bsl(source)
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

/// Извлечь директиву компиляции и (для расширений) информацию о переопределении
/// метода. В грамматике `tree-sitter-bsl` директива компиляции НЕ является
/// дочерним узлом процедуры/функции — она лежит её ПРЕДЫДУЩИМ соседом в
/// `source_file`: `&НаСервере` даёт узел `preprocessor`, внутри которого —
/// `annotation` с текстом директивы (уже включающим `&`); `&Вместо("Foo")` —
/// тот же `preprocessor`, но рядом с `annotation` ещё и `string(string_content)`
/// с именем целевой процедуры. Возвращает (директива, тип_переопределения,
/// цель_переопределения).
///
/// Перед методом может стоять несколько таких соседей: директива компиляции и
/// аннотация расширения в любом порядке (`&НаКлиенте` + `&Перед("Х")`), а между
/// ними и после них — комментарии (`&После("Х") // пометка`). Собираются все
/// подряд идущие соседи-аннотации, комментарии пропускаются; директива — их тексты
/// через пробел в порядке исходника (повтор одной и той же — один раз),
/// переопределение — по первой аннотации расширения среди них.
fn extract_directive(
    node: tree_sitter::Node,
    source: &[u8],
) -> (Option<String>, Option<String>, Option<String>) {
    let mut annotated: Vec<(tree_sitter::Node, tree_sitter::Node)> = Vec::new();
    let mut cur = node.prev_sibling();
    while let Some(prev) = cur {
        match prev.kind() {
            "line_comment" => {}
            "preprocessor" => match find_child_by_kind(prev, "annotation") {
                Some(annotation) => annotated.push((prev, annotation)),
                None => break,
            },
            _ => break,
        }
        cur = prev.prev_sibling();
    }
    annotated.reverse();

    // Одна и та же директива, повторённая подряд (`&НаКлиенте` дважды — платформа
    // это принимает), идёт в текст один раз; регистр букв не различается.
    let mut texts: Vec<&str> = Vec::new();
    for (_, annotation) in &annotated {
        let text = node_text(*annotation, source);
        let repeated = texts
            .iter()
            .any(|seen| seen.to_lowercase() == text.to_lowercase());
        if !(text.is_empty() || repeated) {
            texts.push(text);
        }
    }
    if texts.is_empty() {
        return (None, None, None);
    }
    let directive = texts.join(" ");

    // Имя аннотации без & и в нижнем регистре — для сопоставления с
    // русским/английским названием переопределения расширения.
    let override_of = |text: &str| match text.trim_start_matches('&').to_lowercase().as_str() {
        "перед" | "before" => Some("Перед"),
        "после" | "after" => Some("После"),
        "вместо" | "around" => Some("Вместо"),
        "изменениеиконтроль" | "changeandvalidate" => Some("ИзменениеИКонтроль"),
        _ => None,
    };

    for (prev, annotation) in &annotated {
        if let Some(otype) = override_of(node_text(*annotation, source)) {
            // Цель переопределения — string_content внутри string, лежащего
            // рядом с annotation в том же preprocessor.
            let target = find_child_by_kind(*prev, "string")
                .and_then(|s| find_child_by_kind(s, "string_content"))
                .map(|sc| node_text(sc, source).to_string());
            return (Some(directive), Some(otype.to_string()), target);
        }
    }
    (Some(directive), None, None)
}

/// Контекст обхода AST BSL
struct VisitContext<'a> {
    source: &'a [u8],
    functions: Vec<ParsedFunction>,
    calls: Vec<ParsedCall>,
    variables: Vec<ParsedVariable>,
}

impl<'a> VisitContext<'a> {
    fn new(source: &'a [u8]) -> Self {
        VisitContext {
            source,
            functions: Vec::new(),
            calls: Vec::new(),
            variables: Vec::new(),
        }
    }
}

/// Рекурсивный обход узла AST BSL.
/// - `current_func` — имя ближайшей процедуры/функции-контейнера (для caller у вызовов)
fn visit_node(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    current_func: Option<&str>,
    depth: usize,
) {
    // Ограничение глубины для защиты от переполнения стека
    if too_deep(depth) {
        return;
    }

    match node.kind() {
        "procedure_definition" => {
            visit_proc_or_func(node, ctx, "procedure");
        }
        "function_definition" => {
            visit_proc_or_func(node, ctx, "function");
        }
        "var_definition" => {
            visit_module_var(node, ctx);
        }
        "method_call" => {
            record_method_call(node, ctx, current_func);
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, current_func, depth + 1);
            }
        }
        _ => {
            // Рекурсивно обходим остальные узлы
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit_node(child, ctx, current_func, depth + 1);
            }
        }
    }
}

/// Обработать procedure_definition или function_definition
fn visit_proc_or_func(node: tree_sitter::Node, ctx: &mut VisitContext, proc_type: &str) {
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

    // Параметры из поля parameters
    let arg_list_text = node
        .child_by_field_name("parameters")
        .map(|n| node_text(n, source).to_string());

    // Экспорт: поле export (EXPORT_KEYWORD)
    let is_export = node.child_by_field_name("export").is_some();
    let is_async = node
        .child(0)
        .is_some_and(|child| child.kind() == "ASYNC_KEYWORD");

    // Формируем строку аргументов: текст parameters + суффикс "Экспорт" если нужно
    let args = match (arg_list_text, is_export) {
        (Some(args_str), true) => Some(format!("{} Экспорт", args_str)),
        (Some(args_str), false) => Some(args_str),
        (None, true) => Some("() Экспорт".to_string()),
        (None, false) => None,
    };

    // Директива компиляции + переопределение расширения (annotation лежит в
    // ПРЕДЫДУЩЕМ соседе-preprocessor, не внутри самой процедуры/функции)
    let (directive, override_type, override_target) = extract_directive(node, source);

    // Метаинформация BSL в docstring: тип + директива + экспорт + переопределение.
    let docstring = {
        let mut parts = vec![proc_type.to_string()];
        if let Some(ref d) = directive {
            parts.push(d.clone());
        }
        if is_export {
            parts.push("export".to_string());
        }
        if let (Some(ref ot), Some(ref otgt)) = (&override_type, &override_target) {
            parts.push(format!("override:{ot}({otgt})"));
        }
        Some(parts.join(" "))
    };

    // Полный текст (без предшествующей директивы — она лежит в соседнем узле)
    let body = node_text(node, source).to_string();
    let node_hash = sha256_hex(&body);

    let func_name = name.clone();

    ctx.functions.push(ParsedFunction {
        name,
        qualified_name: None, // В BSL нет вложенных классов
        line_start,
        line_end,
        args,
        // Директива компиляции — не тип результата. Она уже лежит в docstring
        // рядом с видом процедуры, признаком экспорта и переопределением;
        // дублировать её в поле с чужим смыслом нельзя — модель читает
        // `return_type` как объявленный тип возвращаемого значения.
        return_type: None,
        docstring,
        body,
        is_async,
        node_hash,
        override_type,
        override_target,
    });

    // Рекурсивно обходим тело для извлечения вызовов (method_call в любых
    // выражениях: присваивания, условия, аргументы, операторы-вызовы).
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "parameters"
            | "annotation"
            | "EXPORT_KEYWORD"
            | "procedure_definition"
            | "function_definition" => {
                // Не рекурсируем в служебные узлы и вложенные определения
            }
            _ => {
                visit_body_for_calls(child, ctx, Some(&func_name), 1);
            }
        }
    }
}

/// Рекурсивный обход тела процедуры/функции для извлечения вызовов.
/// Ловит КАЖДЫЙ узел `method_call` — это реальный вызов `Имя(args)`; встречается
/// и как оператор-вызов, и внутри любых выражений (присваивания, условия,
/// аргументы). Имя вызываемой процедуры/функции — первый `identifier` внутри
/// method_call; квалификатор (`Модуль`) определяется в record_method_call через
/// родителя (`call_expression`/`access`) → `Модуль.Функция`.
fn visit_body_for_calls(
    node: tree_sitter::Node,
    ctx: &mut VisitContext,
    current_func: Option<&str>,
    depth: usize,
) {
    if too_deep(depth) {
        return;
    }
    if node.kind() == "method_call" {
        record_method_call(node, ctx, current_func);
    }
    // Всегда обходим детей: вложенные вызовы в аргументах (Ф(Г(х))) и любые
    // подвыражения тела.
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        visit_body_for_calls(child, ctx, current_func, depth + 1);
    }
}

/// Записать ребро вызова из узла `method_call`. callee — имя метода (первый
/// `identifier` внутри method_call), СКЛЕЕННОЕ с квалификатором-receiver, если
/// вызов идёт через точку (`Модуль.Метод` → `Модуль.Метод`). Квалификатор
/// вызова `ОбщийМодуль.Метод(1)` в грамматике tree-sitter-bsl:
///   call_expression
///     access( identifier «ОбщийМодуль» )
///     "."
///     method_call( identifier «Метод», arguments )
/// receiver — ПЕРВЫЙ именованный ребёнок родителя (узел access), когда
/// родитель — call_expression/access И у него больше одного именованного
/// ребёнка. Голый вызов `ГолыйВызов(2)` — method_call, чей родитель НЕ
/// call_expression/access, либо родитель access с единственным именованным
/// ребёнком (голова цепочки `Ф().Метод()`). caller — имя процедуры-контейнера.
fn record_method_call(node: tree_sitter::Node, ctx: &mut VisitContext, current_func: Option<&str>) {
    if let Some(callee) = callee_of(node, ctx.source) {
        ctx.calls.push(ParsedCall {
            caller: current_func.unwrap_or("<module>").to_string(),
            callee,
            line: node.start_position().row + 1,
        });
    }
}

/// Имя вызываемого из узла `method_call` — ровно то, что попадает в граф
/// вызовов: голое имя либо `Квалификатор.Метод`, если вызов идёт через цепочку
/// имён. Вынесено отдельно, потому что тем же правилом пользуется структурный
/// разбор (`parse_structure`): имена в контексте вызовов обязаны совпадать с
/// именами в графе, иначе контекст не найдётся.
fn callee_of(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let ident = find_child_by_kind(node, "identifier")?;
    let method = node_text(ident, source).to_string();
    // `?` — тернарный оператор, к результату которого обращаются через точку:
    // грамматике он показан вызовом (`bsl_parse::normalize_for_parser`).
    if method.is_empty() || method == "?" {
        return None;
    }

    let callee = match node.parent() {
        Some(parent)
            if matches!(parent.kind(), "call_expression" | "access")
                && parent.named_child_count() > 1 =>
        {
            let receiver = parent.named_child(0).expect("named_child_count() > 1");
            let q = node_text(receiver, source);
            if is_plain_qualifier(q) {
                format!("{q}.{method}")
            } else if let Some(factory) = module_factory_receiver(receiver, source) {
                format!("{RESULT_CALL_PREFIX}{factory}.{method}")
            } else {
                format!("{RESULT_CALL_PREFIX}{method}")
            }
        }
        _ => method,
    };
    Some(callee)
}

/// Сохраняет только непосредственную фабрику с одним именем модуля в строке
/// или с `"Вид.Имя"` модуля менеджера. Её объявление, отсутствие подмены
/// квалификатора и вид проверяет граф BSL.
fn module_factory_receiver(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let (qualifier, call) = match node.named_child_count() {
        1 => (None, node.named_child(0)?),
        2 => {
            let qualifier = node_text(node.named_child(0)?, source);
            if qualifier.contains('.') || !is_plain_qualifier(qualifier) {
                return None;
            }
            (Some(qualifier), node.named_child(1)?)
        }
        _ => return None,
    };
    if call.kind() != "method_call" {
        return None;
    }
    let name = node_text(call.child_by_field_name("name")?, source);
    let key: String = name.nfc().collect::<String>().to_lowercase();
    if !matches!(key.as_str(), "общиймодуль" | "commonmodule") {
        return None;
    }
    let arguments = call.child_by_field_name("arguments")?;
    let expression = arguments.named_child(0)?;
    let constant = expression.named_child(0)?;
    let literal = constant.named_child(0)?;
    if arguments.named_child_count() != 1
        || expression.named_child_count() != 1
        || constant.kind() != "const_expression"
        || constant.named_child_count() != 1
        || literal.kind() != "string"
    {
        return None;
    }
    let literal = node_text(literal, source);
    let module: String = literal
        .strip_prefix('"')?
        .strip_suffix('"')?
        .nfc()
        .collect();
    let word =
        |part: &str| !part.is_empty() && part.chars().all(|c| c.is_alphanumeric() || c == '_');
    let named = match module.split_once('.') {
        Some((kind, object)) => word(kind) && word(object),
        None => word(&module),
    };
    if !named {
        return None;
    }
    Some(match qualifier {
        Some(qualifier) => format!("{qualifier}.{name}({literal})"),
        None => format!("{name}({literal})"),
    })
}

/// Обработать var_definition — объявление переменной(ых) модуля.
/// `Перем А, Б;` даёт ОДИН var_definition с ДВУМЯ дочерними `variable_spec`
/// (по одному на имя) — в отличие от старой грамматики, где на одно
/// объявление приходилась одна переменная. Экспорт — общий для всего
/// объявления (поле `export` у var_definition).
fn visit_module_var(node: tree_sitter::Node, ctx: &mut VisitContext) {
    let source = ctx.source;

    let value = if node.child_by_field_name("export").is_some() {
        Some("Экспорт".to_string())
    } else {
        None
    };

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "variable_spec" {
            if let Some(name_node) = child.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                if !name.is_empty() {
                    let line = child.start_position().row + 1;
                    ctx.variables.push(ParsedVariable {
                        name,
                        value: value.clone(),
                        line,
                    });
                }
            }
        }
    }
}

/// Главная функция парсинга BSL-файла.
///
/// Обе защиты (отсев двоичного ввода и дедлайн разбора) живут в `parser::types`
/// и общие для всех языков. Здесь проверка двоичности повторяется намеренно:
/// `parse` могут звать напрямую, минуя `parse_guarded`.
fn parse_bsl(source: &str) -> Result<ParseResult> {
    // Защита 1: двоичный .bsl (EDT выгружает защищённые модули поставщика как
    // `ObjectModule.bsl` с двоичным образом 1С) — не отдаём в tree-sitter,
    // иначе он деградирует на бесструктурном вводе и вешает индексацию.
    if looks_binary(source) {
        return Ok(empty_parse_result(source));
    }

    let mut ts_parser = tree_sitter::Parser::new();
    ts_parser
        .set_language(&tree_sitter_bsl::LANGUAGE.into())
        .map_err(|e| anyhow!("Ошибка установки языка tree-sitter-bsl: {}", e))?;

    // Нормализация обходит 6 дефектов грамматики tree-sitter-bsl 0.1.7 (буква ё,
    // тернарный оператор `? (`, `ВызватьИсключение;` без аргумента вне первого
    // оператора Исключения, неразрывный пробел, `# Если`, отрицательное значение
    // параметра по умолчанию). Замены побайтовые с сохранением длины, поэтому
    // смещения узлов совпадают с оригиналом — тексты узлов ниже читаем из
    // ОРИГИНАЛЬНОГО source, а не из нормализованной копии. Без этой нормализации
    // имена рвутся (например, «СчётаУчёта» → «Сч») и часть объявлений теряется.
    // До нормализации затираются маркеры `#Вставка`/`#Удаление` и удаляемые строки
    // (с сохранением позиций), как в сканере методов `bsl-parse`: грамматика их не
    // знает, и маркер внутри многострочной строки под `#Если` ронял разбор модуля целиком.
    let stripped = bsl_parse::strip_extension_directives(source);
    let tree = match bsl_parse::parse_with_normalization(&mut ts_parser, &stripped) {
        Some(t) => t,
        None => {
            // Защита 2: предел времени разбора (`bsl_parse::PARSE_LIMIT`). Методы
            // в файле есть, а в результате их нет: один файл не роняет ошибкой и
            // не вешает всю индексацию.
            let mut result = empty_parse_result(source);
            let reason = if bsl_parse::limit_is_cpu_time() {
                PARSE_STOPPED_BY_CPU
            } else {
                PARSE_STOPPED_BY_CLOCK
            };
            result.incomplete = lost_declarations(&stripped, &[], None, reason);
            return Ok(result);
        }
    };

    let root = tree.root_node();
    let source_bytes = source.as_bytes();

    // Количество строк
    let lines_total = source.lines().count();

    // Обход AST
    let mut ctx = VisitContext::new(source_bytes);
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        visit_node(child, &mut ctx, None, 0);
    }

    // Синтаксическая ошибка может поглотить часть объявлений (например,
    // `Попытка` без `Исключение` съедает процедуры ниже). Само наличие ошибки
    // признаком не считается: у грамматики есть известные безвредные огрехи.
    // Признак ставится, только если объявление из текста не попало в результат.
    let incomplete = if root.has_error() {
        lost_declarations(
            &stripped,
            &ctx.functions,
            first_error_line(root),
            "синтаксическая ошибка: часть процедур и функций не разобрана",
        )
    } else {
        None
    };

    Ok(ParseResult {
        functions: ctx.functions,
        classes: Vec::new(), // BSL не имеет классов
        imports: Vec::new(), // BSL не имеет импортов
        calls: ctx.calls,
        variables: ctx.variables,
        lines_total,
        incomplete,
    })
}

/// Ключ сравнения имён методов: регистр, «ё» и форма Unicode не важны.
pub(crate) fn method_key(name: &str) -> String {
    name.nfc()
        .collect::<String>()
        .to_lowercase()
        .replace('ё', "е")
}

/// Объявления процедур и функций по тексту модуля: имя как в тексте и
/// 1-based строка. Строки и комментарии замаскированы (`Процедура` в литерале
/// объявлением не считается); заголовок без скобки на той же строке пропускается.
fn declared_methods(source: &str) -> Vec<(String, usize)> {
    let masked = bsl_parse::mask_strings_and_comments(source);
    let mut out = Vec::new();
    for (index, line) in masked.lines().enumerate() {
        let mut words = line.split_whitespace();
        let mut word = words.next();
        if word.is_some_and(|w| matches!(method_key(w).as_str(), "асинх" | "async")) {
            word = words.next();
        }
        let Some(keyword) = word else { continue };
        if !matches!(
            method_key(keyword).as_str(),
            "процедура" | "функция" | "procedure" | "function"
        ) {
            continue;
        }
        let rest = words.collect::<Vec<_>>().join(" ");
        let Some((name, _)) = rest.split_once('(') else {
            continue;
        };
        let name = name.trim();
        if !name.is_empty() && !name.contains(char::is_whitespace) {
            out.push((name.to_string(), index + 1));
        }
    }
    out
}

/// Объявления из текста, не попавшие в разобранный результат. Пусто — разбор
/// полон, признака нет.
fn lost_declarations(
    source: &str,
    parsed: &[ParsedFunction],
    error_line: Option<usize>,
    reason: &str,
) -> Option<Box<ParseIncomplete>> {
    let parsed: std::collections::HashSet<String> =
        parsed.iter().map(|f| method_key(&f.name)).collect();
    let mut seen = std::collections::HashSet::new();
    let mut first_lost_line = None;
    let mut missing = Vec::new();
    for (name, line) in declared_methods(source) {
        let key = method_key(&name);
        if !parsed.contains(&key) && seen.insert(key) {
            first_lost_line.get_or_insert(line);
            missing.push(name);
        }
    }
    if missing.is_empty() {
        return None;
    }
    Some(Box::new(ParseIncomplete {
        reason: reason.to_string(),
        line: error_line.or(first_lost_line),
        missing,
    }))
}

/// 1-based строка первого узла `ERROR` или пропущенного токена (`MISSING`).
fn first_error_line(root: tree_sitter::Node) -> Option<usize> {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_error() || node.is_missing() {
            return Some(node.start_position().row + 1);
        }
        if !node.has_error() {
            continue;
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        stack.extend(children.into_iter().rev());
    }
    None
}

/// Вид структурного блока модуля.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BslBlockKind {
    /// Цикл: `Для … По … Цикл`, `Для Каждого … Из … Цикл`, `Пока … Цикл`.
    Loop,
    /// `Попытка … Исключение … КонецПопытки` целиком, вместе с обработчиком.
    Try,
    /// `Если … Тогда … КонецЕсли` вместе со всеми `ИначеЕсли` и `Иначе`.
    If,
}

/// Блок кода со своими границами и глубиной вложенности.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BslBlock {
    pub kind: BslBlockKind,
    /// Строки считаются от 1, границы включительные с обеих сторон.
    pub line_start: usize,
    pub line_end: usize,
    /// 0 — тело процедуры или модуль верхнего уровня.
    pub depth: u32,
}

/// Вызов вместе с контекстом: где именно он стоит в коде.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BslCallSite {
    pub caller: String,
    pub callee: String,
    pub line: usize,
    pub in_loop: bool,
    pub in_exception: bool,
    /// Глубина вложенности блоков на строке вызова.
    pub depth: u32,
}

/// Объявленная переменная: локальная внутри процедуры или модульная.
///
/// Локальные переменные ядро при индексации не собирает (в таблицу `variables`
/// попадают только модульные), поэтому «какие переменные объявлены в этой
/// процедуре» до сих пор приходилось выяснять чтением модуля. Структурный разбор
/// идёт по всему дереву, включая тела процедур, и может отдать их сразу.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BslVariable {
    /// Процедура-владелец; `<module>` — объявление уровня модуля.
    pub caller: String,
    pub name: String,
    pub line: usize,
}

/// Структурный разбор модуля: блоки, вызовы с контекстом и объявленные переменные.
#[derive(Debug, Clone, Default)]
pub struct BslStructure {
    pub blocks: Vec<BslBlock>,
    pub calls: Vec<BslCallSite>,
    pub variables: Vec<BslVariable>,
}

impl BslStructure {
    /// Контекст строки: попадает ли она в цикл, в `Попытку` и как глубоко
    /// вложена. Берётся самый внутренний блок, содержащий строку.
    pub fn context_at(&self, line: usize) -> (bool, bool, u32) {
        let mut in_loop = false;
        let mut in_exception = false;
        let mut deepest: Option<u32> = None;
        for b in &self.blocks {
            if b.line_start <= line && line <= b.line_end {
                match b.kind {
                    BslBlockKind::Loop => in_loop = true,
                    BslBlockKind::Try => in_exception = true,
                    BslBlockKind::If => {}
                }
                deepest = Some(match deepest {
                    Some(d) => d.max(b.depth),
                    None => b.depth,
                });
            }
        }
        (in_loop, in_exception, deepest.map_or(0, |d| d + 1))
    }
}

/// Разобрать структуру модуля BSL: блоки и контекст вызовов.
///
/// Отдельный публичный вход для структурных инструментов (`query_call_sites`,
/// `get_node_structure`, `get_line_context`): они разбирают модуль по
/// требованию, и им нужен и скелет блоков, и привязка вызовов к блокам. Разбор
/// здесь ровно один — второй проход по тому же дереву стоил бы столько же,
/// сколько первый, а модуль полигона разбирается за 7,4 мс.
///
/// Ничего не пишет и не кэширует: кэш — забота вызывающего.
pub fn parse_structure(source: &str) -> BslStructure {
    // Те же защиты, что и у индексации: двоичный модуль поставщика и дедлайн.
    if looks_binary(source) {
        return BslStructure::default();
    }
    let mut ts_parser = tree_sitter::Parser::new();
    if ts_parser
        .set_language(&tree_sitter_bsl::LANGUAGE.into())
        .is_err()
    {
        return BslStructure::default();
    }
    let stripped = bsl_parse::strip_extension_directives(source);
    let Some(tree) = bsl_parse::parse_with_normalization(&mut ts_parser, &stripped) else {
        return BslStructure::default();
    };

    /// Кадр обхода: узел и накопленный контекст.
    struct Frame<'a> {
        node: tree_sitter::Node<'a>,
        depth: u32,
        proc: Option<&'a str>,
        loops: u32,
        tries: u32,
    }

    let source_bytes = source.as_bytes();
    let mut out = BslStructure::default();
    let root = tree.root_node();

    let mut stack: Vec<Frame> = Vec::new();
    let mut cursor = root.walk();
    let top: Vec<Frame> = root
        .children(&mut cursor)
        .map(|node| Frame {
            node,
            depth: 0,
            proc: None,
            loops: 0,
            tries: 0,
        })
        .collect();
    stack.extend(top.into_iter().rev());

    while let Some(frame) = stack.pop() {
        let (mut depth, mut loops, mut tries) = (frame.depth, frame.loops, frame.tries);
        let mut proc = frame.proc;
        let node = frame.node;
        let start = node.start_position().row + 1;
        let end = node.end_position().row + 1;

        match node.kind() {
            "procedure_definition" | "function_definition" => {
                proc = node
                    .child_by_field_name("name")
                    .map(|n| node_text(n, source_bytes));
            }
            "for_statement" | "for_each_statement" | "while_statement" => {
                out.blocks.push(BslBlock {
                    kind: BslBlockKind::Loop,
                    line_start: start,
                    line_end: end,
                    depth,
                });
                depth += 1;
                loops += 1;
            }
            "try_statement" => {
                out.blocks.push(BslBlock {
                    kind: BslBlockKind::Try,
                    line_start: start,
                    line_end: end,
                    depth,
                });
                depth += 1;
                tries += 1;
            }
            "if_statement" => {
                out.blocks.push(BslBlock {
                    kind: BslBlockKind::If,
                    line_start: start,
                    line_end: end,
                    depth,
                });
                depth += 1;
            }
            "var_statement" => {
                // Локальное объявление внутри процедуры: грамматика даёт
                // `var_statement` с идентификаторами напрямую — без
                // `variable_spec`, который есть у модульного `var_definition`.
                // Именно поэтому ядро при индексации локальные переменные не
                // собирает: его обход смотрит только на `var_definition`.
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    if child.kind() != "identifier" {
                        continue;
                    }
                    let name = node_text(child, source_bytes).to_string();
                    if name.is_empty() {
                        continue;
                    }
                    out.variables.push(BslVariable {
                        caller: proc.unwrap_or("<module>").to_string(),
                        name,
                        line: child.start_position().row + 1,
                    });
                }
            }
            "variable_spec" => {
                // Ловим сам спецификатор, а не узел объявления: `Перем А, Б;`
                // даёт один узел объявления с двумя `variable_spec`, но имя
                // узла-объявления у модуля и у тела процедуры оказалось разным —
                // а спецификатор один и тот же.
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = node_text(name_node, source_bytes).to_string();
                    if !name.is_empty() {
                        out.variables.push(BslVariable {
                            caller: proc.unwrap_or("<module>").to_string(),
                            name,
                            line: name_node.start_position().row + 1,
                        });
                    }
                }
            }
            "method_call" => {
                if let Some(callee) = callee_of(node, source_bytes) {
                    out.calls.push(BslCallSite {
                        caller: proc.unwrap_or("<module>").to_string(),
                        callee,
                        line: start,
                        in_loop: loops > 0,
                        in_exception: tries > 0,
                        depth,
                    });
                }
            }
            _ => {}
        }

        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        // `Для Каждого Х Из Выбрать() Цикл`, `Для И = Начало() По …`: вызов до этого
        // слова выполняется один раз, перед циклом.
        let body_from = match node.kind() {
            "for_each_statement" => Some("DO_KEYWORD"),
            "for_statement" => Some("TO_KEYWORD"),
            _ => None,
        }
        .and_then(|keyword| children.iter().position(|c| c.kind() == keyword))
        .unwrap_or(0);
        for (n, child) in children.into_iter().enumerate().rev() {
            stack.push(Frame {
                node: child,
                depth,
                proc,
                loops: loops - u32::from(n < body_from),
                tries,
            });
        }
    }

    out.blocks.sort_by_key(|b| (b.line_start, b.line_end));
    out.calls.sort_by_key(|c| c.line);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::LanguageParser;

    /// Структурный разбор: блоки, контекст вызовов и совпадение имён с графом.
    #[test]
    fn structure_reports_blocks_and_call_context() {
        let source = "Процедура Тест()\n    Подготовить();\n    Попытка\n        Для Каждого Строка Из Товары Цикл\n            Обработать(Строка);\n        КонецЦикла;\n    Исключение\n        ЗаписатьОшибку();\n    КонецПопытки;\n    ОбщегоНазначения.Сообщить(\"готово\");\nКонецПроцедуры";
        let s = parse_structure(source);

        let try_block = s
            .blocks
            .iter()
            .find(|b| b.kind == BslBlockKind::Try)
            .expect("Попытка должна быть блоком");
        assert_eq!(
            (try_block.line_start, try_block.line_end, try_block.depth),
            (3, 9, 0)
        );
        let loop_block = s
            .blocks
            .iter()
            .find(|b| b.kind == BslBlockKind::Loop)
            .expect("цикл должен быть блоком");
        assert_eq!(
            (loop_block.line_start, loop_block.line_end, loop_block.depth),
            (4, 6, 1)
        );

        let call = |name: &str| {
            s.calls
                .iter()
                .find(|c| c.callee == name)
                .unwrap_or_else(|| panic!("нет вызова {name}"))
        };

        let plain = call("Подготовить");
        assert_eq!(
            (plain.line, plain.in_loop, plain.in_exception, plain.depth),
            (2, false, false, 0)
        );

        let in_both = call("Обработать");
        assert_eq!(
            (
                in_both.line,
                in_both.in_loop,
                in_both.in_exception,
                in_both.depth
            ),
            (5, true, true, 2)
        );

        let in_catch = call("ЗаписатьОшибку");
        assert_eq!(
            (
                in_catch.line,
                in_catch.in_loop,
                in_catch.in_exception,
                in_catch.depth
            ),
            (8, false, true, 1)
        );

        // Квалифицированный вызов остаётся таким же, как в графе вызовов.
        let qualified = call("ОбщегоНазначения.Сообщить");
        assert_eq!(qualified.depth, 0);
        assert!(!qualified.in_loop && !qualified.in_exception);

        // Вызыватель — процедура-контейнер, у всех вызовов одна.
        assert!(s.calls.iter().all(|c| c.caller == "Тест"));
    }

    /// Выборка в заголовке `Для Каждого` и начало `Для` вычисляются один раз, а
    /// условие `Пока` — на каждом шаге.
    #[test]
    fn loop_header_is_in_loop_only_when_repeated() {
        let source = "Процедура П()\n\
            Для Каждого Х Из Выбрать() Цикл\n Тело1();\n\
            Для Н = Начало() По 5 Цикл\n Тело2();\n КонецЦикла;\n КонецЦикла;\n\
            Пока Дальше() Цикл\n Тело3();\n КонецЦикла;\n\
            КонецПроцедуры\n";
        let s = parse_structure(source);
        let calls: Vec<_> = s
            .calls
            .iter()
            .map(|c| (c.callee.as_str(), c.in_loop))
            .collect();
        assert_eq!(
            calls,
            [
                ("Выбрать", false),
                ("Тело1", true),
                // Сам этот цикл стоит в теле внешнего.
                ("Начало", true),
                ("Тело2", true),
                ("Дальше", true),
                ("Тело3", true),
            ]
        );
    }

    /// Контекст строки: самый внутренний блок и признаки цикла и `Попытки`.
    #[test]
    fn structure_context_at_line() {
        // `Попытка` без `Исключение` — невалидный BSL: грамматика такой блок не
        // собирает, и тест на нём проверял бы не то, что задумано.
        let source = "Процедура Тест()\n    Для Каждого Строка Из Товары Цикл\n        Попытка\n            Обработать(Строка);\n        Исключение\n            ЗаписатьОшибку();\n        КонецПопытки;\n    КонецЦикла;\nКонецПроцедуры";
        let s = parse_structure(source);
        assert_eq!(s.context_at(1), (false, false, 0));
        assert_eq!(s.context_at(2), (true, false, 1));
        assert_eq!(s.context_at(4), (true, true, 2));
        assert_eq!(s.context_at(9), (false, false, 0));
    }

    /// Глубокая вложенность считается целиком.
    #[test]
    fn structure_depth_has_no_ceiling() {
        let source = format!(
            "Процедура Тест()\n{}Вызов();\n{}КонецПроцедуры",
            "Если А Тогда\n".repeat(300),
            "КонецЕсли;\n".repeat(300)
        );
        let s = parse_structure(&source);
        assert_eq!(s.calls.len(), 1);
        assert_eq!(s.calls[0].depth, 300);
        assert_eq!(s.context_at(302), (false, false, 300));
    }

    /// Двоичный модуль поставщика не разбирается — как и при индексации.
    #[test]
    fn structure_skips_binary_module() {
        let s = parse_structure("\u{0}\u{1}\u{2}бинарный");
        assert!(s.blocks.is_empty());
        assert!(s.calls.is_empty());
    }

    /// Переменные: модульная и локальные, с владельцем и строкой объявления.
    #[test]
    fn structure_collects_variables_with_scope() {
        let source =
            "Перем Модульная;\nПроцедура Тест()\n    Перем А, Б;\n    А = 1;\nКонецПроцедуры";
        let s = parse_structure(source);
        let got: Vec<(&str, &str, usize)> = s
            .variables
            .iter()
            .map(|v| (v.caller.as_str(), v.name.as_str(), v.line))
            .collect();
        assert_eq!(
            got,
            vec![
                ("<module>", "Модульная", 1),
                ("Тест", "А", 3),
                ("Тест", "Б", 3),
            ]
        );
    }

    #[test]
    fn structure_keeps_callers_separate_across_siblings() {
        let parsed = parse_structure(
            "Procedure First()\n If True Then\n Work();\n EndIf;\nEndProcedure\n\
             Procedure Second()\n Work();\nEndProcedure\n",
        );
        let owners: Vec<_> = parsed
            .calls
            .iter()
            .map(|call| call.caller.as_str())
            .collect();
        assert_eq!(owners, ["First", "Second"]);
    }

    #[test]
    fn test_parse_bsl_async_declarations() {
        let parser = BslParser::new();
        let source = "\
&AtClient
Async Procedure AskUser() Export
    Answer = Await DoQueryBoxAsync(\"Go?\");
EndProcedure

Асинх Функция ПолучитьДанные()
    Возврат Ждать ЗагрузитьДанные();
КонецФункции

Procedure Sync()
    Message(\"async\");
EndProcedure";
        let parsed = parser.parse(source, "test.bsl").unwrap();
        let methods: Vec<_> = parsed
            .functions
            .iter()
            .map(|function| {
                (
                    function.name.as_str(),
                    function.is_async,
                    function.docstring.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            methods,
            [
                ("AskUser", true, Some("procedure &AtClient export")),
                ("ПолучитьДанные", true, Some("function")),
                ("Sync", false, Some("procedure")),
            ]
        );
    }

    #[test]
    fn test_parse_bsl_procedure() {
        let parser = BslParser::new();
        let source = "Процедура ПриОткрытии()\n    Сообщить(\"Привет\");\nКонецПроцедуры";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "ПриОткрытии");
    }

    #[test]
    fn test_parse_bsl_function() {
        let parser = BslParser::new();
        let source = "Функция ПолучитьДанные(Параметр1, Параметр2) Экспорт\n    Возврат Параметр1 + Параметр2;\nКонецФункции";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "ПолучитьДанные");
    }

    #[test]
    fn test_parse_bsl_with_directive() {
        let parser = BslParser::new();
        let source = "&НаСервере\nПроцедура ОбработатьНаСервере()\n    // код\nКонецПроцедуры";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "ОбработатьНаСервере");
    }

    #[test]
    fn test_parse_bsl_calls() {
        let parser = BslParser::new();
        let source = "Процедура Тест()\n    Сообщить(\"Привет\");\n    Рез = ОбщегоНазначения.ЗначениеРеквизита(Объект);\n    ОбщийМодуль.МетодМодуля();\nКонецПроцедуры";
        let result = parser.parse(source, "test.bsl").unwrap();
        let names: Vec<&str> = result.calls.iter().map(|c| c.callee.as_str()).collect();
        // Неквалифицированный вызов-оператор — остаётся голым именем (точки нет).
        assert!(
            names.contains(&"Сообщить"),
            "Сообщить не найден: {:?}",
            names
        );
        // Главный кейс: вызов ФУНКЦИИ в ВЫРАЖЕНИИ через общий модуль —
        // квалификатор приклеен: `ОбщегоНазначения.ЗначениеРеквизита`.
        assert!(
            names.contains(&"ОбщегоНазначения.ЗначениеРеквизита"),
            "склеенный вызов функции в выражении не найден: {:?}",
            names
        );
        // Квалифицированный вызов-процедура (call_statement) — тоже склеен.
        assert!(
            names.contains(&"ОбщийМодуль.МетодМодуля"),
            "склеенный МетодМодуля не найден: {:?}",
            names
        );
        // Голый метод без модуля не должен появляться отдельно для
        // квалифицированных вызовов (квалификатор приклеен).
        assert!(
            !names.contains(&"ЗначениеРеквизита") && !names.contains(&"МетодМодуля"),
            "квалифицированный вызов попал в callee голым: {:?}",
            names
        );
        // Имена модулей-приёмников не должны попадать в callee как отдельные «вызовы».
        assert!(
            !names.contains(&"ОбщегоНазначения") && !names.contains(&"ОбщийМодуль"),
            "имя модуля ошибочно записано как отдельный вызов: {:?}",
            names
        );
    }

    #[test]
    fn test_parse_bsl_calls_qualified_and_bare() {
        // Простейший прямой случай из плана миграции: один квалифицированный
        // и один голый вызов, оба операторы верхнего уровня тела процедуры.
        let parser = BslParser::new();
        let source =
            "Процедура Тест()\n    ОбщийМодуль.Метод(1);\n    ГолыйВызов(2);\nКонецПроцедуры";
        let result = parser.parse(source, "test.bsl").unwrap();
        let names: Vec<&str> = result.calls.iter().map(|c| c.callee.as_str()).collect();
        assert!(names.contains(&"ОбщийМодуль.Метод"), "callee: {:?}", names);
        assert!(names.contains(&"ГолыйВызов"), "callee: {:?}", names);
    }

    /// Методы результата выражения остаются видимы без ложного локального адреса.
    #[test]
    fn test_parse_bsl_calls_receiver_expression() {
        let parser = BslParser::new();
        let source = "Процедура Тест()\n    Ф(1).Метод();\n    Массив[0].Другой();\nКонецПроцедуры";
        let result = parser.parse(source, "test.bsl").unwrap();
        let names: Vec<&str> = result.calls.iter().map(|c| c.callee.as_str()).collect();

        assert_eq!(names, ["Ф", "().Метод", "().Другой"]);
    }

    #[test]
    fn test_parse_bsl_immediate_module_factory_receivers() {
        let source = r#"Процедура Тест()
    Возврат Основные.ОбщийМодуль("Справка").Открыть();
    CommonModule("Help").Open();
    Query.Execute().Unload();
    Основные.ОбщийМодуль(Имя).Другой();
КонецПроцедуры"#;
        let result = BslParser::new().parse(source, "test.bsl").unwrap();
        let expected = [
            "Основные.ОбщийМодуль",
            "().Основные.ОбщийМодуль(\"Справка\").Открыть",
            "CommonModule",
            "().CommonModule(\"Help\").Open",
            "Query.Execute",
            "().Unload",
            "Основные.ОбщийМодуль",
            "().Другой",
        ];
        let names: Vec<_> = result.calls.iter().map(|c| c.callee.as_str()).collect();
        assert_eq!(names, expected);
        let structure = parse_structure(source);
        let names: Vec<_> = structure.calls.iter().map(|c| c.callee.as_str()).collect();
        assert_eq!(names, expected);
    }

    /// Фабрика с `"Вид.Имя"` модуля менеджера сохраняется так же; строка из
    /// пустой части, из трёх частей или с пробелом в части — нет.
    #[test]
    fn test_parse_bsl_manager_module_factory_receivers() {
        let source = r#"Процедура Тест()
    Основные.ОбщийМодуль("Справочники.Организации").Открыть();
    CommonModule("Catalogs.Items").Open();
    ОбщийМодуль("Справочники.").Пустой();
    ОбщийМодуль("Справочники.Организации.Открыть").Лишний();
    ОбщийМодуль(".Организации").БезВида();
    ОбщийМодуль("Справочники.Имя Объекта").СПробелом();
КонецПроцедуры"#;
        let expected = [
            "Основные.ОбщийМодуль",
            "().Основные.ОбщийМодуль(\"Справочники.Организации\").Открыть",
            "CommonModule",
            "().CommonModule(\"Catalogs.Items\").Open",
            "ОбщийМодуль",
            "().Пустой",
            "ОбщийМодуль",
            "().Лишний",
            "ОбщийМодуль",
            "().БезВида",
            "ОбщийМодуль",
            "().СПробелом",
        ];
        let result = BslParser::new().parse(source, "test.bsl").unwrap();
        let names: Vec<_> = result.calls.iter().map(|c| c.callee.as_str()).collect();
        assert_eq!(names, expected);
        let structure = parse_structure(source);
        let names: Vec<_> = structure.calls.iter().map(|c| c.callee.as_str()).collect();
        assert_eq!(names, expected);
    }

    #[test]
    fn test_parse_bsl_module_vars() {
        let parser = BslParser::new();
        let source = "Перем МояПеременная Экспорт;\nПерем ВтораяПеременная;\n\nПроцедура Тест()\nКонецПроцедуры";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert!(result.variables.len() >= 2);
    }

    #[test]
    fn test_parse_bsl_multiple_vars_single_declaration() {
        // `Перем А, Б;` — одно объявление, но ДВЕ переменные (variable_spec
        // каждая). В старой грамматике на объявление приходилась одна переменная.
        let parser = BslParser::new();
        let source = "Перем А, Б;";
        let result = parser.parse(source, "test.bsl").unwrap();
        let names: Vec<&str> = result.variables.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, vec!["А", "Б"], "переменные: {:?}", names);
    }

    #[test]
    fn test_parse_bsl_var_export_value() {
        let parser = BslParser::new();
        let source = "Перем Г Экспорт;";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(result.variables.len(), 1);
        assert_eq!(result.variables[0].value.as_deref(), Some("Экспорт"));
    }

    #[test]
    fn test_parse_bsl_english_keywords() {
        let parser = BslParser::new();
        let source = "Procedure OnOpen() Export\n    Message(\"Hello\");\nEndProcedure";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "OnOpen");
    }

    #[test]
    fn test_parse_bsl_export_marker() {
        let parser = BslParser::new();
        // Функция с Экспорт — в args должен быть суффикс "Экспорт"
        let source = "Функция ПолучитьДанные(Пар1) Экспорт\n    Возврат Пар1;\nКонецФункции";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(result.functions.len(), 1);
        let f = &result.functions[0];
        assert!(f.args.as_deref().unwrap_or("").contains("Экспорт"));
    }

    #[test]
    fn test_parse_bsl_directive_in_docstring() {
        let parser = BslParser::new();
        let source = "&НаКлиенте\nПроцедура НаКлиенте()\nКонецПроцедуры";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(result.functions.len(), 1);
        let f = &result.functions[0];
        // Директива компиляции хранится в docstring…
        assert!(
            f.docstring.as_deref().unwrap_or("").contains("&НаКлиенте"),
            "директива не попала в docstring: {:?}",
            f.docstring
        );
        // …и НЕ подменяет собой тип возвращаемого значения
        assert!(
            f.return_type.is_none(),
            "директива не должна лежать в return_type: {:?}",
            f.return_type
        );
    }

    #[test]
    fn test_parse_bsl_docstring_contains_type() {
        let parser = BslParser::new();
        let source = "Процедура МояПроц()\nКонецПроцедуры";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(result.functions.len(), 1);
        // docstring содержит "procedure"
        let doc = result.functions[0].docstring.as_deref().unwrap_or("");
        assert!(doc.contains("procedure"));
    }

    #[test]
    fn test_parse_bsl_override_before() {
        let parser = BslParser::new();
        let source = "&Перед(\"ОригинальнаяПроцедура\")\nПроцедура Ext_ОригинальнаяПроцедура()\nКонецПроцедуры";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(result.functions.len(), 1);
        let f = &result.functions[0];
        assert_eq!(f.override_type.as_deref(), Some("Перед"));
        assert_eq!(f.override_target.as_deref(), Some("ОригинальнаяПроцедура"));
        // Директива тоже должна быть извлечена — в docstring
        assert!(
            f.docstring.as_deref().unwrap_or("").contains("&Перед"),
            "директива не попала в docstring: {:?}",
            f.docstring
        );
    }

    #[test]
    fn test_parse_bsl_override_instead() {
        let parser = BslParser::new();
        let source = "&Вместо(\"ПолучитьДанные\")\nФункция Ext_ПолучитьДанные()\n    Возврат 42;\nКонецФункции";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(result.functions.len(), 1);
        let f = &result.functions[0];
        assert_eq!(f.override_type.as_deref(), Some("Вместо"));
        assert_eq!(f.override_target.as_deref(), Some("ПолучитьДанные"));
    }

    #[test]
    fn test_parse_bsl_adjacent_literals_keep_next_method() {
        // `Формат(Ч, "" "ЧГ=")` в аргументах вызова: без нормализации процедура
        // «растягивалась» до конца модуля и следующая пропадала из индекса.
        let parser = BslParser::new();
        let source = "&НаКлиенте\r\nПроцедура А()\r\n\tТ = Формат(1, \"\" \"ЧГ=\");\r\nКонецПроцедуры\r\n\r\n&НаКлиенте\r\nПроцедура Б()\r\n\tЛог();\r\nКонецПроцедуры";
        let result = parser.parse(source, "Module.bsl").unwrap();
        let spans: Vec<(&str, usize, usize)> = result
            .functions
            .iter()
            .map(|f| (f.name.as_str(), f.line_start, f.line_end))
            .collect();
        assert_eq!(spans, [("А", 2, 4), ("Б", 7, 9)]);
    }

    #[test]
    fn adjacent_literals_on_new_lines_keep_original_method_spans() {
        let argument = "Функция Тест() Экспорт\n\tВозврат Ф(\"А,\"\n\"Б,\");\nКонецФункции\n\nФункция Следующая() Экспорт\n\tВозврат 1;\nКонецФункции";
        let conditional = "#Если Сервер Тогда\nФункция Тест()\n\tВозврат\n\"A\"\n\"B:All functions\"\n\"C:All windows\";\nКонецФункции\n\nФункция Следующая() Экспорт\n\tВозврат 1;\nКонецФункции\n#КонецЕсли";
        for (original, expected) in [
            (argument, [("Тест", 1, 4), ("Следующая", 6, 8)]),
            (conditional, [("Тест", 2, 7), ("Следующая", 9, 11)]),
        ] {
            for content in [original.to_string(), original.replace('\n', "\r\n")] {
                let source = format!("\u{feff}{content}");
                let result = BslParser::new().parse(&source, "Module.bsl").unwrap();
                let spans: Vec<_> = result
                    .functions
                    .iter()
                    .map(|f| (f.name.as_str(), f.line_start, f.line_end))
                    .collect();
                assert_eq!(spans, expected, "{source}");
            }
        }
    }

    #[test]
    fn test_parse_bsl_directive_and_annotation_together() {
        // Директива и аннотация в любом порядке, комментарий после аннотации:
        // переопределение распознаётся, директива компиляции не теряется.
        let parser = BslParser::new();
        let cases = [
            (
                "&НаКлиенте\n&Перед(\"ПриОткрытии\")\nПроцедура Расш_ПриОткрытии(Отказ)\nКонецПроцедуры",
                "Перед",
                "ПриОткрытии",
                "&НаКлиенте",
            ),
            (
                "&Вместо(\"ПриЗаписи\")\n&НаСервере\nПроцедура Расш_ПриЗаписи(Отказ)\nКонецПроцедуры",
                "Вместо",
                "ПриЗаписи",
                "&НаСервере",
            ),
            (
                "&After(\"BeforeWrite\") // note\nProcedure Ext_BeforeWrite(Cancel)\nEndProcedure",
                "После",
                "BeforeWrite",
                "&After",
            ),
        ];
        for (source, otype, target, directive) in cases {
            let result = parser.parse(source, "test.bsl").unwrap();
            assert_eq!(result.functions.len(), 1, "{source}");
            let f = &result.functions[0];
            assert_eq!(f.override_type.as_deref(), Some(otype), "{source}");
            assert_eq!(f.override_target.as_deref(), Some(target), "{source}");
            assert!(
                f.docstring.as_deref().unwrap_or("").contains(directive),
                "{source}: {:?}",
                f.docstring
            );
        }
    }

    #[test]
    fn test_parse_bsl_repeated_directive_is_written_once() {
        // Одна и та же директива дважды подряд (в том числе через пустую строку,
        // комментарий и в другом регистре) — платформа такое принимает. В описании
        // метода она нужна один раз; разные директивы сохраняются обе.
        let parser = BslParser::new();
        for (source, docstring) in [
            (
                "&НаКлиенте\r\n&НаКлиенте\r\nПроцедура А()\r\nКонецПроцедуры",
                "procedure &НаКлиенте",
            ),
            (
                "&AtServer\n\n// note\n&ATSERVER\nProcedure A() Export\nEndProcedure",
                "procedure &AtServer export",
            ),
            (
                "&НаКлиенте\n&Перед(\"ПриОткрытии\")\nПроцедура А()\nКонецПроцедуры",
                "procedure &НаКлиенте &Перед override:Перед(ПриОткрытии)",
            ),
        ] {
            let result = parser.parse(source, "Module.bsl").unwrap();
            assert_eq!(result.functions.len(), 1, "{source}");
            assert_eq!(
                result.functions[0].docstring.as_deref(),
                Some(docstring),
                "{source}"
            );
        }
    }

    #[test]
    fn test_parse_bsl_override_after() {
        let parser = BslParser::new();
        let source = "&После(\"ПриЗаписи\")\nПроцедура Ext_ПриЗаписи()\nКонецПроцедуры";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(result.functions.len(), 1);
        let f = &result.functions[0];
        assert_eq!(f.override_type.as_deref(), Some("После"));
        assert_eq!(f.override_target.as_deref(), Some("ПриЗаписи"));
    }

    #[test]
    fn test_parse_bsl_no_override_for_regular_directive() {
        let parser = BslParser::new();
        let source = "&НаСервере\nПроцедура Тест()\nКонецПроцедуры";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(result.functions.len(), 1);
        let f = &result.functions[0];
        assert!(f.override_type.is_none());
        assert!(f.override_target.is_none());
        assert!(
            f.docstring.as_deref().unwrap_or("").contains("&НаСервере"),
            "директива не попала в docstring: {:?}",
            f.docstring
        );
    }

    /// #138: модуль из четырёх методов; во втором `Попытка` без `Исключение`.
    fn four_methods(handler: &str) -> String {
        format!(
            "Процедура Первая()\n\tА();\nКонецПроцедуры\n\n\
             Процедура Вторая()\n\tПопытка\n\t\tБ();\n{handler}\tКонецПопытки;\nКонецПроцедуры\n\n\
             Процедура Третья()\n\tВ();\nКонецПроцедуры\n\n\
             Функция Четвёртая() Экспорт\n\tВозврат 1;\nКонецФункции\n"
        )
    }

    #[test]
    fn try_without_except_marks_lost_methods() {
        let result = BslParser::new()
            .parse(&four_methods(""), "Module.bsl")
            .unwrap();
        let names: Vec<&str> = result.functions.iter().map(|f| f.name.as_str()).collect();
        let incomplete = result
            .incomplete
            .as_deref()
            .unwrap_or_else(|| panic!("нет признака неполноты, разобрано {names:?}"));
        assert!(names.len() < 4, "{names:?}");
        // Потеряно ровно то, чего нет в результате, в порядке объявления.
        let expected: Vec<String> = ["Первая", "Вторая", "Третья", "Четвёртая"]
            .into_iter()
            .filter(|n| !names.contains(n))
            .map(String::from)
            .collect();
        assert_eq!(incomplete.missing, expected);
        assert!(
            incomplete.line.is_some_and(|line| (5..=8).contains(&line)),
            "{incomplete:?}"
        );
    }

    #[test]
    fn repaired_module_has_no_incomplete_mark() {
        let result = BslParser::new()
            .parse(&four_methods("\tИсключение\n\t\tГ();\n"), "Module.bsl")
            .unwrap();
        assert_eq!(result.functions.len(), 4);
        assert_eq!(result.incomplete, None);
    }

    #[test]
    fn known_grammar_workarounds_are_not_incomplete() {
        for src in [
            "Процедура СчётаУчёта()\nКонецПроцедуры",
            "Процедура П()\n Попытка\n  А();\n Исключение\n  Если Б Тогда\n   ВызватьИсключение;\n  КонецЕсли;\n КонецПопытки;\nКонецПроцедуры",
            "Функция Ф(А)\n Возврат ?(А, 1, 2);\nКонецФункции",
            // Слово «Процедура» в строке и комментарии объявлением не считается.
            "Процедура П()\n С = \"Процедура Х()\";\n // Функция Y()\nКонецПроцедуры",
            "",
        ] {
            let result = BslParser::new().parse(src, "Module.bsl").unwrap();
            assert_eq!(result.incomplete, None, "{src}");
        }
    }

    #[test]
    fn test_parse_bsl_normalizes_yo_letter() {
        // Буква «ё» не входит в диапазон идентификатора грамматики tree-sitter-bsl
        // (`[\wа-я_]`) — без нормализации имя рвётся на «Сч». Проверяем, что
        // normalize_for_parser в parse_bsl восстанавливает полное имя.
        let parser = BslParser::new();
        let source = "Процедура СчётаУчёта()\nКонецПроцедуры";
        let result = parser.parse(source, "test.bsl").unwrap();
        assert_eq!(
            result.functions.len(),
            1,
            "функция не найдена: {:?}",
            result.functions
        );
        assert_eq!(result.functions[0].name, "СчётаУчёта");
    }

    #[test]
    fn test_extension_markers_inside_multiline_string() {
        // В теле `&ИзменениеИКонтроль` маркеры `#Удаление`/`#Вставка` стоят и между
        // строками многострочного текста запроса — платформа это допускает. Без
        // затирания маркеров грамматика рвала строковый литерал: текст запроса шёл
        // в вызовы (`ЗНАЧЕНИЕ`, `О`), а под `#Если` терялся весь метод.
        let parser = BslParser::new();
        let method = [
            "&ИзменениеИКонтроль(\"ТекстЗапроса\")",
            "Функция Расш_ТекстЗапроса()",
            "\tТекст = \"",
            "\t|ВЫБРАТЬ",
            "\t#Удаление",
            "\t|\tЛОЖЬ КАК Флаг,",
            "\t#КонецУдаления",
            "\t#Вставка",
            "\t|\t\tКОГДА Т.Вид = \"\"О\"\"",
            "\t| \t\t\tИЛИ НЕ(&Элемент = НЕОПРЕДЕЛЕНО ИЛИ &Элемент = ЗНАЧЕНИЕ(Справочник.Элементы.ПустаяСсылка))",
            "\t#КонецВставки",
            "\t|\";",
            "\tПосле();",
            "\tВозврат Текст;",
            "КонецФункции",
        ];
        let plain = method.join("\r\n");
        let wrapped = format!("#Если Сервер Тогда\r\n{plain}\r\n#КонецЕсли");
        for source in [plain.as_str(), wrapped.as_str()] {
            let result = parser.parse(source, "ManagerModule.bsl").unwrap();
            assert_eq!(result.functions.len(), 1, "метод потерян: {source}");
            assert_eq!(
                result.functions[0].override_type.as_deref(),
                Some("ИзменениеИКонтроль")
            );
            let callees: Vec<&str> = result.calls.iter().map(|c| c.callee.as_str()).collect();
            assert_eq!(callees, ["После"], "текст запроса разобран как код");
        }
    }

    #[test]
    fn test_binary_source_yields_empty_not_hang() {
        // .bsl с двоичным содержимым (EDT-защищённый модуль поставщика) не должен
        // парситься tree-sitter'ом: возвращаем пустой результат, без зависания.
        let parser = BslParser::new();
        let binary = "\u{0}\u{2}binary\u{0}image content";
        let result = parser.parse(binary, "ObjectModule.bsl").unwrap();
        assert_eq!(result.functions.len(), 0);
    }
}
