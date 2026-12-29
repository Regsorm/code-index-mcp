//! Правило адресации (е): вызов общего модуля через переменную.
//!
//! Необязательные подсистемы БСП вызываются через переменную, в которую общий
//! модуль кладут по имени:
//!
//! ```text
//! Если ОбщегоНазначения.ПодсистемаСуществует("СтандартныеПодсистемы.РаботаСФайлами") Тогда
//!     МодульРаботаСФайлами = ОбщегоНазначения.ОбщийМодуль("РаботаСФайлами");
//!     МодульРаботаСФайлами.ПриСозданииНаСервере(ЭтотОбъект);
//! КонецЕсли;
//! ```
//!
//! В графе вызов записан как `МодульРаботаСФайлами.ПриСозданииНаСервере`:
//! квалификатор — имя переменной, а не модуля. Правило (в) такой вызов не
//! адресует, отсев удаляет его как вызов метода объекта, и у процедуры общего
//! модуля, которую зовут только так, вызывающих нет. Здесь адрес выводится из
//! присваивания в той же процедуре, которое доходит до вызова ([`flow`]).
//!
//! Если вызовы `М.Метод` одной процедуры ведут в разные модули, строка графа на
//! пару «процедура, вызов» одна, а адресов несколько. Тогда на каждый адрес идёт
//! своя строка, и к вызову приписаны модуль и места ([`split_site_callee`]):
//! `М.Метод@Модуль:3,7`.
//!
//! Серверная фабрика БСП с именем вида `"Вид.Имя"` возвращает модуль менеджера
//! объекта (`ОбщегоНазначения.ОбщийМодуль("Справочники.ВерсииФайлов")`, ветка
//! `СерверныйМодульМенеджера`). Вызов через такую переменную получает адрес
//! экспортной процедуры модуля менеджера ([`MANAGER_FOLDERS`]) — при тех же
//! условиях, что и вызов общего модуля, и только у фабрики с этой веткой
//! ([`returns_manager_modules`]): клиентская `ОбщегоНазначенияКлиент.ОбщийМодуль`
//! её не имеет.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use code_index_core::parser::bsl::RESULT_CALL_PREFIX;
use rayon::prelude::*;
use rusqlite::params;
use unicode_normalization::UnicodeNormalization;

use super::*;
use crate::code_usages::{is_word, scan_line, STRING_MARKER};
use crate::tools::name_key;

mod callbacks;
mod flow;
mod local;

pub(crate) use callbacks::*;

/// Слова, после которых начинается оператор: присваивание стоит только там.
/// После `Если`, `Пока`, `Возврат`, `И` и прочих та же запись `Имя = …` —
/// сравнение. Конец блока — тоже: оператор за ним без `;` разбор принимает.
const STATEMENT_START_WORDS: [&str; 18] = [
    "конецесли",
    "endif",
    "конеццикла",
    "enddo",
    "конецпопытки",
    "endtry",
    "тогда",
    "then",
    "иначе",
    "else",
    "цикл",
    "do",
    "попытка",
    "try",
    "исключение",
    "except",
    "экспорт",
    "export",
];

/// Слова, за которыми идёт переменная цикла (`Для Имя = …`, `Для Каждого Имя Из`):
/// это тоже присваивание.
const LOOP_VARIABLE_WORDS: [&str; 4] = ["для", "for", "каждого", "each"];

/// Объявление переменной: имена из него упоминанием не считаются.
const DECLARATION_WORDS: [&str; 2] = ["перем", "var"];

const EXPORT_WORDS: [&str; 2] = ["экспорт", "export"];

/// Конструктор: аргументы `Новый Тип(…)` переприсвоить переменную не могут.
const NEW_WORDS: [&str; 2] = ["новый", "new"];

/// `Выполнить` и `Вычислить` исполняют текст, в котором переменную можно
/// переприсвоить или передать в процедуру.
const EXECUTE_WORDS: [&str; 4] = ["выполнить", "execute", "вычислить", "eval"];

/// Папки видов, модуль менеджера которых фабрика возвращает по имени
/// `"Вид.Имя"`: список `СерверныйМодульМенеджера` БСП. Русская функция
/// `ОбщийМодуль` принимает только русское имя коллекции, английская
/// `CommonModule` — только английское (без учёта регистра), иначе бросает
/// исключение. Русское имя коллекции — из общей таблицы видов
/// ([`collection_folder_pairs`](crate::code_usages::collection_folder_pairs)).
const MANAGER_FOLDERS: [&str; 16] = [
    "Constants",
    "InformationRegisters",
    "AccumulationRegisters",
    "AccountingRegisters",
    "CalculationRegisters",
    "Catalogs",
    "Documents",
    "Reports",
    "DataProcessors",
    "BusinessProcesses",
    "DocumentJournals",
    "Tasks",
    "ChartsOfAccounts",
    "ExchangePlans",
    "ChartsOfCharacteristicTypes",
    "ChartsOfCalculationTypes",
];

/// Виды модуля менеджера из [`MANAGER_FOLDERS`]: русское имя коллекции и папка.
fn manager_kinds() -> &'static [(&'static str, &'static str)] {
    static KINDS: std::sync::OnceLock<Vec<(&'static str, &'static str)>> =
        std::sync::OnceLock::new();
    KINDS.get_or_init(|| {
        let pairs = crate::code_usages::collection_folder_pairs();
        MANAGER_FOLDERS
            .iter()
            .filter_map(|&folder| {
                pairs
                    .iter()
                    .find(|&&(name, f)| f == folder && name != folder)
                    .map(|&(ru, _)| (ru, folder))
            })
            .collect()
    })
}

/// Вид модуля менеджера по папке выгрузки, без учёта регистра.
fn manager_kind(folder: &str) -> Option<(&'static str, &'static str)> {
    manager_kinds()
        .iter()
        .copied()
        .find(|(_, en)| en.eq_ignore_ascii_case(folder))
}

/// Модуль менеджера в литерале фабрики `function` (ключ [`name_key`]):
/// `"Вид.Имя"` → `"<Папка>.<Имя>"`, если вид — из [`MANAGER_FOLDERS`] на языке
/// функции. Иначе фабрика бросает исключение, и адреса нет. Имя объекта
/// сверяется при поиске модуля ([`repository_modules`]): `"Вид.Имя.Лишнее"`
/// модуля не находит, потому что каталога объекта с точкой в имени в выгрузке
/// нет (имя объекта метаданных — идентификатор).
fn manager_literal(function: &str, literal: &str) -> Option<String> {
    let (kind, object) = literal.split_once('.')?;
    let kind = name_key(kind);
    let russian = function == FACTORY_KEYS[0];
    manager_kinds()
        .iter()
        .find(|(ru, en)| name_key(if russian { ru } else { en }) == kind)
        .map(|(_, folder)| format!("{folder}.{object}"))
}

/// Все прочтения пути как модуля менеджера — для отбора зависимых пачки, с
/// запасом: `…/<Папка>/<Объект>/Ext/ManagerModule.bsl` (Конфигуратор) и
/// `…/<Папка>/<Объект>/ManagerModule.bsl` (EDT), папка — вид модуля менеджера.
/// Путь вида `Reports/Tasks/Ext/ManagerModule.bsl` подходит под оба. Адрес
/// берёт одно прочтение — то же, что прямой вызов менеджера
/// ([`classify_module`](super::exported::classify_module), Конфигуратор первым).
fn manager_module_readings(path: &str) -> Vec<(&'static str, &'static str, &str)> {
    let tail: Vec<&str> = path.rsplit('/').take(4).collect();
    let mut out = Vec::new();
    if let ["ManagerModule.bsl", "Ext", name, dir] = tail[..] {
        out.extend(manager_kind(dir).map(|(ru, en)| (ru, en, name)));
    }
    if let ["ManagerModule.bsl", name, dir, ..] = tail[..] {
        out.extend(manager_kind(dir).map(|(ru, en)| (ru, en, name)));
    }
    out
}

/// Слова, перед которыми последний оператор блока может стоять без `;`.
const BLOCK_END_WORDS: [&str; 18] = [
    "конецесли",
    "endif",
    "иначе",
    "else",
    "иначеесли",
    "elsif",
    "конеццикла",
    "enddo",
    "исключение",
    "except",
    "конецпопытки",
    "endtry",
    "конецпроцедуры",
    "endprocedure",
    "конецфункции",
    "endfunction",
    "конецобласти",
    "endregion",
];

/// Лексема тела процедуры: слово (ключ [`name_key`]), строковый литерал или
/// прочий знак. Комментарии и пробелы отброшены, содержимое литералов не
/// разбирается как код.
#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    Str(String),
    Sym(char),
    /// Строка-директива целиком. Нераспознанная остаётся лексемами с `#`.
    Directive(Directive),
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Directive {
    If,
    ElseIf,
    Else,
    EndIf,
    Insert,
    Delete,
    EndDelete,
}

/// Директива, если строка состоит только из неё.
fn directive(line: &[Token]) -> Option<Directive> {
    let kind = match word(line, 1).filter(|_| sym(line, 0, '#'))? {
        "если" | "if" => Directive::If,
        "иначеесли" | "elsif" | "elseif" => Directive::ElseIf,
        "иначе" | "else" => Directive::Else,
        "конецесли" | "endif" => Directive::EndIf,
        "вставка" | "insert" | "конецвставки" | "endinsert" => Directive::Insert,
        "удаление" | "delete" => Directive::Delete,
        "конецудаления" | "enddelete" => Directive::EndDelete,
        _ => return None,
    };
    let whole = match kind {
        Directive::If | Directive::ElseIf => {
            let ends = |t: &Token| matches!(t, Token::Word(w) if w == "тогда" || w == "then");
            line.iter().position(ends) == Some(line.len() - 1)
        }
        _ => line.len() == 2,
    };
    whole.then_some(kind)
}

fn lex(body: &str) -> Vec<Token> {
    lex_lines(body).0
}

/// Лексемы тела и номер строки каждой, считая первую строку тела нулевой.
fn lex_lines(body: &str) -> (Vec<Token>, Vec<usize>) {
    let mut out: Vec<Token> = Vec::new();
    let mut lines: Vec<usize> = Vec::new();
    let mut in_string = false;
    for (number, raw) in body.split('\n').enumerate() {
        // NFC до разбора: в NFD буква с диакритикой разбивала бы слово.
        let raw: String = raw.strip_suffix('\r').unwrap_or(raw).nfc().collect();
        let (code, strings, carry) = scan_line(&raw, in_string);
        in_string = carry;
        let chars: Vec<char> = code.chars().collect();
        let mut line: Vec<Token> = Vec::new();
        let mut ordinal = 0usize;
        let mut i = 0usize;
        while i < chars.len() {
            let c = chars[i];
            let token = if c == STRING_MARKER {
                ordinal += 1;
                i += 1;
                Token::Str(strings.get(ordinal - 1).cloned().unwrap_or_default())
            } else if is_word(c) {
                let start = i;
                while i < chars.len() && is_word(chars[i]) {
                    i += 1;
                }
                Token::Word(name_key(&chars[start..i].iter().collect::<String>()))
            } else {
                i += 1;
                if c.is_whitespace() {
                    continue;
                }
                Token::Sym(c)
            };
            line.push(token);
        }
        // Строка области (`#`, ключевое слово, у `#Область` имя) на код не
        // влияет и выбрасывается. С кодом в хвосте она остаётся, и `#` даёт
        // отказ, как любая условная директива.
        let region = match word(&line, 1).filter(|_| sym(&line, 0, '#')) {
            Some("область" | "region") => {
                line.len() == 2 || (line.len() == 3 && word(&line, 2).is_some())
            }
            Some("конецобласти" | "endregion") => line.len() == 2,
            _ => false,
        };
        if let Some(kind) = directive(&line) {
            line = vec![Token::Directive(kind)];
        }
        if !region {
            lines.resize(lines.len() + line.len(), number);
            out.extend(line);
        }
    }
    (out, lines)
}

/// Есть ли в теле условные директивы.
fn has_directives(lx: &[Token]) -> bool {
    lx.iter()
        .any(|t| matches!(t, Token::Sym('#') | Token::Directive(_)))
}

fn word(lx: &[Token], k: usize) -> Option<&str> {
    match lx.get(k) {
        Some(Token::Word(w)) => Some(w.as_str()),
        _ => None,
    }
}

fn sym(lx: &[Token], k: usize, c: char) -> bool {
    matches!(lx.get(k), Some(Token::Sym(s)) if *s == c)
}

/// Начинается ли с лексемы `i` оператор.
fn statement_start(lx: &[Token], i: usize) -> bool {
    if i == 0 {
        return true;
    }
    match &lx[i - 1] {
        // `)` перед именем бывает только в конце заголовка процедуры,
        // `:` — только после метки `~Метка:`.
        Token::Sym(c) => matches!(c, ';' | ')' | ':'),
        Token::Word(w) => STATEMENT_START_WORDS.contains(&w.as_str()),
        Token::Str(_) => false,
        Token::Directive(_) => true,
    }
}

fn statement_end(lx: &[Token], i: usize) -> bool {
    match lx.get(i) {
        None | Some(Token::Sym(';') | Token::Directive(_)) => true,
        Some(Token::Word(w)) => BLOCK_END_WORDS.contains(&w.as_str()),
        Some(_) => false,
    }
}

/// Имя модуля из правой части присваивания, начинающейся с лексемы `j`:
/// `<Квалификатор>.ОбщийМодуль("Имя")` целиком до конца оператора, где функция —
/// из тех, что `qualifiers` числит за квалификатором; голая форма
/// `ОбщийМодуль("Имя")` — только с функцией из `bare`. Литерал с точкой — модуль
/// менеджера, `"<Папка>.<Имя>"` ([`manager_literal`]), и только у фабрики,
/// которая его отдаёт ([`returns_manager_modules`]).
fn module_literal(
    lx: &[Token],
    j: usize,
    qualifiers: &FunctionSets,
    shadowed: &HashSet<&str>,
    bare: &HashMap<String, bool>,
) -> Option<String> {
    let (k, functions) = match (sym(lx, j + 1, '.'), word(lx, j)) {
        (true, Some(q)) => (j + 2, qualifiers.get(q).filter(|_| !shadowed.contains(q))?),
        (false, _) => (j, bare),
        _ => return None,
    };
    factory_literal(lx, k, functions)
}

/// Имя модуля из вызова `ОбщийМодуль("Имя")` с лексемы `k` до конца оператора.
fn factory_literal(lx: &[Token], k: usize, functions: &HashMap<String, bool>) -> Option<String> {
    let name = match lx.get(k + 2) {
        Some(Token::Str(s)) => s,
        _ => return None,
    };
    let (function, &managers) = functions.get_key_value(word(lx, k)?)?;
    let is_call = sym(lx, k + 1, '(') && sym(lx, k + 3, ')');
    if !(is_call && statement_end(lx, k + 4)) {
        return None;
    }
    if name.contains('.') {
        manager_literal(function, name).filter(|_| managers)
    } else {
        Some(name.clone())
    }
}

const EVALUATE_WORDS: [&str; 2] = ["вычислить", "eval"];

/// Имя из `Вычислить("Имя")` с лексемы `k`. Так внешние обработки получают общий
/// модуль, которого в конфигурации может не быть. Любой другой текст — не имя.
fn evaluated_module(lx: &[Token], k: usize) -> Option<&str> {
    let call = word(lx, k).is_some_and(|w| EVALUATE_WORDS.contains(&w))
        && !sym(lx, k.wrapping_sub(1), '.')
        && sym(lx, k + 1, '(')
        && sym(lx, k + 3, ')');
    match lx.get(k + 2) {
        Some(Token::Str(s)) if call => {
            let starts = s.chars().next().is_some_and(|c| !c.is_ascii_digit());
            (starts && s.chars().all(is_word)).then_some(s)
        }
        _ => None,
    }
}

/// Откуда берутся модули: `qualifiers` — модули-фабрики
/// и их функции `ОбщийМодуль` / `CommonModule`, `bare` — функции модуля
/// вызывающего для голой формы, `module_vars` и `globals` — переменные, которые
/// может переприсвоить другая процедура. Каждое условие закреплено случаем
/// табличных тестов `module_variable_calls_*`.
struct Context<'a> {
    qualifiers: &'a FunctionSets,
    bare: &'a HashMap<String, bool>,
    module_vars: &'a HashSet<String>,
    globals: &'a HashSet<String>,
    /// Местные функции без параметров, которые возвращают общий модуль по имени.
    makers: &'a HashMap<String, Vec<String>>,
    /// Местная процедура → номера параметров, которые она не меняет.
    readonly: &'a HashMap<String, HashSet<usize>>,
}

/// Квалификаторы фабрики, которые процедура подменяет: имя стоит не перед точкой
/// (параметр, `Перем`, присваивание) или есть среди переменных модуля.
fn shadowed_qualifiers<'a>(lx: &'a [Token], context: &Context<'_>) -> HashSet<&'a str> {
    (0..lx.len())
        .filter(|&i| !sym(lx, i.wrapping_sub(1), '.'))
        .filter_map(|i| word(lx, i).map(|w| (i, w)))
        .filter(|(_, w)| context.qualifiers.contains_key(*w))
        .filter(|(i, w)| {
            !sym(lx, i + 1, '.') || context.module_vars.contains(*w) || context.globals.contains(*w)
        })
        .map(|(_, w)| w)
        .collect()
}

/// Вызов `Приёмник.Метод(` в теле процедуры: ключи имён, строка от начала тела и
/// модули, которые могут быть в приёмнике (ключ → имя, как записано: общий
/// модуль из литерала или `"<Папка>.<Имя>"`, см. [`manager_literal`]).
struct ReceiverCall {
    receiver: String,
    method: String,
    line: usize,
    modules: std::collections::BTreeMap<String, String>,
}

/// Что даёт тело процедуры: вызовы через переменную и приёмники-фабрики
/// (`ОбщийМодуль("Имя").Метод()`) с их модулями.
#[derive(Default)]
struct Receivers {
    calls: Vec<ReceiverCall>,
    results: HashMap<String, String>,
}

fn receivers(body: &str, context: &Context<'_>, callees: &[String]) -> Receivers {
    let (tokens, lines) = lex_lines(body);
    let lx = tokens.as_slice();
    let shadowed = shadowed_qualifiers(lx, context);
    let mut reads = flow::reads(lx, context, &shadowed, &HashSet::new());
    let mut out = Receivers::default();
    for i in 0..lx.len().saturating_sub(3) {
        let (Some(receiver), Some(method)) = (word(lx, i), word(lx, i + 2)) else {
            continue;
        };
        if sym(lx, i + 1, '.') && sym(lx, i + 3, '(') && !sym(lx, i.wrapping_sub(1), '.') {
            out.calls.push(ReceiverCall {
                receiver: receiver.to_string(),
                method: method.to_string(),
                // Строка вызова в индексе — строка имени метода.
                line: lines[i + 2],
                modules: reads.remove(&i).unwrap_or_default().modules,
            });
        }
    }
    for callee in callees {
        let Some((receiver, _)) = callee
            .strip_prefix(RESULT_CALL_PREFIX)
            .and_then(|call| call.rsplit_once('.'))
        else {
            continue;
        };
        let Context {
            qualifiers, bare, ..
        } = *context;
        if let Some(module) = module_literal(&lex(receiver), 0, qualifiers, &shadowed, bare) {
            out.results
                .insert(format!("{RESULT_CALL_PREFIX}{receiver}"), module);
        }
    }
    out
}

/// Отделяет в `callee_proc_name` приписку о модуле и местах вызова. Имя в языке
/// начаться с неё не может. Номера строк — от начала процедуры: правка выше по
/// файлу их не меняет.
const SITE_MARK: char = '@';

fn site_callee(written: &str, module: &str, lines: &std::collections::BTreeSet<usize>) -> String {
    let lines: Vec<String> = lines.iter().map(usize::to_string).collect();
    format!("{written}{SITE_MARK}{module}:{}", lines.join(","))
}

/// `М.Метод@Модуль:3,7` → вызов, как записан, и строки от начала процедуры.
pub(crate) fn split_site_callee(callee: &str) -> Option<(&str, Vec<usize>)> {
    let (written, place) = callee.split_once(SITE_MARK)?;
    let lines = place.rsplit_once(':')?.1;
    let lines = lines.split(',').map(str::parse).collect::<Result<_, _>>();
    Some((written, lines.ok()?))
}

/// Вызов, как записан в коде.
pub(crate) fn written_callee(callee: &str) -> &str {
    split_site_callee(callee).map_or(callee, |(written, _)| written)
}

/// Один ли параметр в списке `args` из справочника функций (`(Имя) Экспорт`).
/// Запятая внутри строкового значения по умолчанию параметры не делит.
fn has_one_parameter(args: &str) -> bool {
    let inner = match (args.find('('), args.rfind(')')) {
        (Some(open), Some(close)) if open < close => &args[open + 1..close],
        _ => return false,
    };
    let mut in_string = false;
    let mut commas = 0usize;
    for c in inner.chars() {
        match c {
            '"' => in_string = !in_string,
            ',' if !in_string => commas += 1,
            _ => {}
        }
    }
    commas == 0 && !inner.trim().is_empty()
}

/// Грубый отбор тела вызывающей процедуры: упомянуты ли `ОбщийМодуль` /
/// `CommonModule` в любом регистре. Ищется `модуль`, а не `общиймодуль`: в NFD
/// буква `й` занимает две кодовые точки.
fn mentions_factory(body: &str) -> bool {
    let lower = body.to_lowercase();
    lower.contains("модуль") || lower.contains("commonmodule")
}

/// Ключи [`name_key`] имени функции-фабрики.
const FACTORY_KEYS: [&str; 2] = ["общиймодуль", "commonmodule"];

/// Функции модуля менеджера, которыми фабрика отдаёт его по имени `"Вид.Имя"`
/// (ключи [`name_key`]): ветка `ОбщегоНазначения.ОбщийМодуль` БСП.
const MANAGER_BRANCH_KEYS: [&str; 2] = ["серверныймодульменеджера", "servermanagermodule"];

/// Подтверждает ветку БСП, которая для имени с одной точкой непосредственно
/// возвращает менеджер по исходному параметру. Допускает проверку в первом
/// операторе функции или в первой ветке `ИначеЕсли` после проверки наличия
/// обычного общего модуля: у его имени точек быть не может. При условной
/// компиляции или другой структуре адрес менеджера остаётся неизвестным.
fn returns_manager_modules(body: &str) -> bool {
    let tokens = lex(body);
    if has_directives(&tokens) {
        return false;
    }

    let [Token::Word(declaration), Token::Word(_), Token::Sym('('), parameters @ ..] =
        tokens.as_slice()
    else {
        return false;
    };
    if !matches!(declaration.as_str(), "функция" | "function") {
        return false;
    }
    let parameters = match parameters {
        [Token::Word(mode), rest @ ..] if matches!(mode.as_str(), "знач" | "val") => rest,
        _ => parameters,
    };
    let [Token::Word(parameter), Token::Sym(')'), body @ ..] = parameters else {
        return false;
    };
    let body = match body {
        [Token::Word(export), rest @ ..] if EXPORT_WORDS.contains(&export.as_str()) => rest,
        _ => body,
    };
    let branch = match word(body, 0) {
        Some("если" | "if") if returns_manager_in_dotted_branch(&body[1..], parameter) => {
            return true;
        }
        Some("если" | "if") => first_else_if_after_common_module_check(body, parameter),
        _ => None,
    };
    branch.is_some_and(|tokens| returns_manager_in_dotted_branch(tokens, parameter))
}

fn first_else_if_after_common_module_check<'a>(
    body: &'a [Token],
    parameter: &str,
) -> Option<&'a [Token]> {
    let checks = [
        format!("Если Метаданные.ОбщиеМодули.Найти({parameter}) <> Неопределено Тогда"),
        format!("If Metadata.CommonModules.Find({parameter}) <> Undefined Then"),
    ];
    let body = checks
        .iter()
        .find_map(|check| body.strip_prefix(lex(check).as_slice()))?;
    let mut nested = 0;
    for (index, token) in body.iter().enumerate() {
        let Token::Word(word) = token else { continue };
        match word.as_str() {
            "если" | "if" => nested += 1,
            "конецесли" | "endif" if nested > 0 => nested -= 1,
            "иначеесли" | "elsif" | "elseif" if nested == 0 => {
                return Some(&body[index + 1..])
            }
            "иначе" | "else" | "конецесли" | "endif" if nested == 0 => return None,
            _ => {}
        }
    }
    None
}

fn returns_manager_in_dotted_branch(tokens: &[Token], parameter: &str) -> bool {
    let checks = [
        format!("СтрЧислоВхождений({parameter}, \".\") = 1 Тогда"),
        format!("StrOccurrenceCount({parameter}, \".\") = 1 Then"),
    ];
    let Some(
        [Token::Word(keyword), Token::Word(helper), Token::Sym('('), Token::Word(argument), Token::Sym(')'), rest @ ..],
    ) = checks
        .iter()
        .find_map(|check| tokens.strip_prefix(lex(check).as_slice()))
    else {
        return false;
    };
    matches!(keyword.as_str(), "возврат" | "return")
        && MANAGER_BRANCH_KEYS.contains(&helper.as_str())
        && argument == parameter
        && (sym(rest, 0, ';') || word(rest, 0).is_some_and(|word| BLOCK_END_WORDS.contains(&word)))
}

/// Ключ (модуль или путь) → ключи функций `ОбщийМодуль` / `CommonModule` и
/// признак «отдаёт модуль менеджера» ([`returns_manager_modules`]).
type FunctionSets = HashMap<String, HashMap<String, bool>>;

/// Функции `ОбщийМодуль` / `CommonModule`, которые общие модули экспортируют
/// (ключи [`name_key`]): по ключу имени модуля-квалификатора и по пути модуля.
/// Функция берётся, если у каждой функции модуля с тем же ключом (в любом
/// регистре, под `#Если`, экспортной или нет) и у одноимённых модулей ровно
/// один параметр. Модуль менеджера она отдаёт, если это верно для каждой из
/// них.
fn factory_functions(conn: &rusqlite::Connection) -> Result<(FunctionSets, FunctionSets)> {
    // Имя в любом регистре начинается с одной из этих пар букв: диапазоны
    // `idx_ep_name` дают все написания без чтения справочника целиком, ключ
    // сверяется здесь (SQLite не сворачивает регистр кириллицы).
    const PREFIXES: [&str; 8] = ["ОБ", "Об", "оБ", "об", "CO", "Co", "cO", "co"];
    let mut names_in = conn.prepare(
        "SELECT path, name FROM exported_procs WHERE repo = ?1 AND name >= ?2 AND name < ?3",
    )?;
    // Признаки складываются через «и», от порядка путей результат не зависит;
    // порядок задан, чтобы обход был воспроизводим от прогона к прогону.
    let mut exported: std::collections::BTreeMap<String, HashSet<String>> =
        std::collections::BTreeMap::new();
    for prefix in PREFIXES {
        let mut upper: Vec<char> = prefix.chars().collect();
        upper[1] = char::from_u32(upper[1] as u32 + 1).unwrap_or(upper[1]);
        let upper: String = upper.into_iter().collect();
        let mut rows = names_in.query(params![REPO_DEFAULT, prefix, upper])?;
        while let Some(r) = rows.next()? {
            let (path, name): (String, String) = (r.get(0)?, r.get(1)?);
            let function = name_key(&name);
            if FACTORY_KEYS.contains(&function.as_str()) && common_module_name(&path).is_some() {
                exported.entry(path).or_default().insert(function);
            }
        }
    }
    // Тело — отдельным запросом и только у самой фабрики: остальные функции
    // модуля (до сотен на модуль) его не требуют.
    let mut functions_of = conn.prepare(
        "SELECT fn.id, fn.name, fn.args FROM files fl JOIN functions fn ON fn.file_id = fl.id \
         WHERE fl.path = ?1",
    )?;
    let mut body_of = conn.prepare("SELECT body FROM functions WHERE id = ?1")?;
    // (один параметр, отдаёт модуль менеджера) — у каждой функции с этим ключом.
    let mut by_owner: HashMap<(String, String), (bool, bool)> = HashMap::new();
    let mut by_path = FunctionSets::new();
    for (path, functions) in exported {
        let mut traits: HashMap<String, (bool, bool)> = HashMap::new();
        let mut rows = functions_of.query(params![path])?;
        while let Some(r) = rows.next()? {
            let (id, name, args): (i64, String, Option<String>) = (r.get(0)?, r.get(1)?, r.get(2)?);
            let function = name_key(&name);
            if FACTORY_KEYS.contains(&function.as_str()) {
                let body: Option<String> = body_of.query_row(params![id], |b| b.get(0))?;
                let (one, managers) = traits.entry(function).or_insert((true, true));
                *one &= has_one_parameter(&args.unwrap_or_default());
                *managers &= returns_manager_modules(&body.unwrap_or_default());
            }
        }
        let owner = name_key(common_module_name(&path).unwrap_or_default());
        for function in functions {
            let (one, managers) = traits.get(&function).copied().unwrap_or((false, false));
            let both = by_owner
                .entry((owner.clone(), function.clone()))
                .or_insert((true, true));
            both.0 &= one;
            both.1 &= managers;
            if one {
                by_path
                    .entry(path.clone())
                    .or_default()
                    .insert(function, managers);
            }
        }
    }
    let mut qualifiers = FunctionSets::new();
    for ((owner, function), (_, managers)) in by_owner.into_iter().filter(|(_, (one, _))| *one) {
        qualifiers
            .entry(owner)
            .or_default()
            .insert(function, managers);
    }
    Ok((qualifiers, by_path))
}

/// Модуль приложения или внешнего соединения: в нём объявляются экспортные
/// глобальные переменные.
fn is_application_module(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with("applicationmodule.bsl") || lower.ends_with("externalconnectionmodule.bsl")
}

/// Пути общих модулей и модулей менеджера по ключу имени.
type ModulePaths = HashMap<String, Vec<String>>;

/// Общие модули репозитория по ключу имени ([`name_key`]), модули менеджера по
/// ключу `"<Папка>.<Имя>"` и экспортные переменные модулей приложения и внешнего
/// соединения (глобальные) во всех конфигурациях репозитория — за один проход по
/// путям файлов.
fn repository_modules(conn: &rusqlite::Connection) -> Result<(ModulePaths, HashSet<String>)> {
    let mut modules = ModulePaths::new();
    let mut application_files: Vec<i64> = Vec::new();
    let mut st = conn.prepare(
        "SELECT id, path FROM files WHERE path LIKE '%CommonModules/%/Module.bsl' \
            OR path LIKE '%ManagerModule.bsl' \
            OR path LIKE '%ApplicationModule.bsl' OR path LIKE '%ExternalConnectionModule.bsl'",
    )?;
    let mut rows = st.query([])?;
    while let Some(r) = rows.next()? {
        let (id, path): (i64, String) = (r.get(0)?, r.get(1)?);
        if is_application_module(&path) {
            application_files.push(id);
            continue;
        }
        if let Some(owner) = common_module_name(&path) {
            modules.entry(name_key(owner)).or_default().push(path);
            continue;
        }
        if let ("manager", Some(object), Some(folder)) = super::exported::classify_module(&path) {
            if let Some((_, folder)) = manager_kind(&folder) {
                let key = name_key(&format!("{folder}.{object}"));
                modules.entry(key).or_default().push(path.clone());
            }
        }
    }
    let mut globals = HashSet::new();
    let mut st = conn.prepare("SELECT name, value FROM variables WHERE file_id = ?1")?;
    for id in application_files {
        let mut rows = st.query(params![id])?;
        while let Some(r) = rows.next()? {
            let value: Option<String> = r.get(1)?;
            if value.is_some_and(|v| EXPORT_WORDS.contains(&name_key(&v).as_str())) {
                globals.insert(name_key(&r.get::<_, String>(0)?));
            }
        }
    }
    Ok((modules, globals))
}

/// Вызов фабрики в теле процедуры: ключи квалификатора (`""` — голая форма),
/// литерала-аргумента (`""` — аргумент не литерал) и переменной, которой
/// присвоен результат (`""` — не присваивание).
struct FactoryCall {
    qualifier: String,
    literal: String,
    variable: String,
}

/// Квалификатор записи о `Вычислить("Имя")`: знак не может начинать имя.
const EVALUATED: &str = "=";

/// Вызовы фабрики в теле процедуры и модули из `Вычислить("Имя")`.
fn factory_calls(lx: &[Token]) -> Vec<FactoryCall> {
    let mut out = Vec::new();
    for k in 0..lx.len() {
        if let Some(name) = evaluated_module(lx, k) {
            let variable = match k.checked_sub(2) {
                Some(v) if sym(lx, k - 1, '=') => word(lx, v).unwrap_or_default(),
                _ => "",
            };
            out.push(FactoryCall {
                qualifier: EVALUATED.to_string(),
                literal: name_key(name),
                variable: variable.to_string(),
            });
            continue;
        }
        let is_factory_call =
            word(lx, k).is_some_and(|f| FACTORY_KEYS.contains(&f)) && sym(lx, k + 1, '(');
        if !is_factory_call {
            continue;
        }
        let (qualifier, start) = match k.checked_sub(2) {
            Some(q) if sym(lx, k - 1, '.') => (word(lx, q).unwrap_or_default(), q),
            _ => ("", k),
        };
        let literal = match lx.get(k + 2) {
            Some(Token::Str(s)) => name_key(s),
            _ => String::new(),
        };
        let variable = match start.checked_sub(2) {
            Some(v) if sym(lx, start - 1, '=') => word(lx, v).unwrap_or_default(),
            _ => "",
        };
        out.push(FactoryCall {
            qualifier: qualifier.to_string(),
            literal,
            variable: variable.to_string(),
        });
    }
    out
}

/// Пересобрать `module_variable_users`: по всему репозиторию (`files` — `None`,
/// вызовы берутся из `direct_edge_files`) или по файлам пакета (из `calls`).
/// Процедура попадает туда, если среди её вызовов есть фабрика; квалификатор,
/// литерал и переменная берутся из тела, а не разобранный вызов пишется как `*`.
/// Транзакцией не управляет.
fn update_module_variable_users(
    conn: &rusqlite::Connection,
    files: Option<&[String]>,
) -> Result<()> {
    // Процедура → зовёт ли она фабрику (иначе только `Вычислить`).
    let mut candidates: HashMap<(String, String), bool> = HashMap::new();
    let mut take = |file: String, caller: String, callee: &str| {
        let function = callee.rsplit_once('.').map_or(callee, |(_, f)| f);
        let function = name_key(function);
        let factory = FACTORY_KEYS.contains(&function.as_str());
        if factory || EVALUATE_WORDS.contains(&function.as_str()) {
            *candidates.entry((file, caller)).or_default() |= factory;
        }
    };
    match files {
        None => {
            conn.execute(
                "DELETE FROM module_variable_users WHERE repo = ?1",
                params![REPO_DEFAULT],
            )?;
            // `ОбщийМодуль` в любом регистре кончается на `ль` (`GLOB` с классами
            // букв: `LIKE` не сворачивает кириллицу, а `'%ь'` берёт и все глаголы
            // на `-ть`), `CommonModule` сворачивает `LIKE`; имя сверяется в `take`.
            let mut st = conn.prepare(
                "SELECT source_file, caller, callee FROM direct_edge_files \
                 WHERE repo = ?1 AND (callee GLOB '*[лЛ][ьЬ]' OR callee LIKE '%module' \
                    OR callee GLOB '[вВ][ыЫ][чЧ][иИ][сС]*' OR callee LIKE 'eval')",
            )?;
            let mut rows = st.query(params![REPO_DEFAULT])?;
            while let Some(r) = rows.next()? {
                take(r.get(0)?, r.get(1)?, &r.get::<_, String>(2)?);
            }
        }
        Some(paths) => {
            let mut del =
                conn.prepare("DELETE FROM module_variable_users WHERE repo = ?1 AND file = ?2")?;
            let mut st = conn.prepare(
                "SELECT c.caller, c.callee FROM calls c JOIN files f ON f.id = c.file_id \
                 WHERE f.path = ?1",
            )?;
            for path in paths {
                del.execute(params![REPO_DEFAULT, path])?;
                let mut rows = st.query(params![path])?;
                while let Some(r) = rows.next()? {
                    take(path.clone(), r.get(0)?, &r.get::<_, String>(1)?);
                }
            }
        }
    }
    record_users(conn, candidates)
}

fn record_users(
    conn: &rusqlite::Connection,
    candidates: HashMap<(String, String), bool>,
) -> Result<()> {
    // У типовых имён тысячи совпадений по всему репозиторию. Унарный
    // плюс исключает индекс имени, оставляя SQLite поиск по file_id.
    let mut body_of = conn.prepare(
        "SELECT fn.body FROM files fl CROSS JOIN functions fn ON fn.file_id = fl.id \
         WHERE fl.path = ?1 AND +fn.name = ?2",
    )?;
    let mut ins = conn.prepare(
        "INSERT OR IGNORE INTO module_variable_users \
         (repo, file, caller, qualifier, literal, variable) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut calls_of = conn.prepare(
        "SELECT DISTINCT c.caller, c.callee FROM files f CROSS JOIN calls c ON c.file_id = f.id \
         WHERE f.path = ?1 AND instr(c.callee, '.') = 0 AND c.caller IS NOT NULL",
    )?;
    let mut local_names = local::LocalNames::default();
    for ((file, caller), calls_factory) in candidates {
        let mut calls = Vec::new();
        let mut rows = body_of.query(params![file, caller])?;
        while let Some(r) = rows.next()? {
            let source = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            let tokens = lex(&source);
            let factories = factory_calls(&tokens);
            // Кто зовёт функцию, которая возвращает модуль, зависит от того же имени.
            if let Some(modules) = local::made_modules(&tokens) {
                let function = name_key(&caller);
                let mut sites = calls_of.query(params![file])?;
                while let Some(site) = sites.next()? {
                    if name_key(&site.get::<_, String>(1)?) != function {
                        continue;
                    }
                    let user: String = site.get(0)?;
                    for module in &modules {
                        ins.execute(params![
                            REPO_DEFAULT,
                            file,
                            user,
                            format!("@{EVALUATED}"),
                            name_key(module),
                            ""
                        ])?;
                    }
                }
            }
            for (target, call) in local::possible_transfers(&tokens, &factories) {
                if let Some(name) = local_names.lookup(conn, &file, target)? {
                    ins.execute(params![
                        REPO_DEFAULT,
                        file,
                        name,
                        format!("@{}", call.qualifier),
                        call.literal,
                        call.variable
                    ])?;
                }
            }
            calls.extend(factories);
        }
        if calls.is_empty() && calls_factory {
            let any = "*".to_string();
            calls.push(FactoryCall {
                qualifier: any.clone(),
                literal: any.clone(),
                variable: any,
            });
        }
        for call in calls {
            ins.execute(params![
                REPO_DEFAULT,
                file,
                caller,
                call.qualifier,
                call.literal,
                call.variable
            ])?;
        }
    }
    Ok(())
}

/// Правила, по которым выведены адреса вызовов через переменную. Меняются
/// правила — меняется и значение: индекс прежней версии перерешает такие вызовы
/// один раз при открытии, без полной перестройки.
const RECEIVERS_STATE: &str = "2";

/// Run once on indexes that already track factory calls. Restore pruned
/// edges from direct_edge_files, using the same scope as the watcher.
pub(crate) fn upgrade_module_receivers(conn: &rusqlite::Connection) -> Result<()> {
    let available:i64=conn.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN
         ('module_variable_users','module_variable_state','direct_edge_files','proc_call_graph','exported_procs')",
        [],|r|r.get(0))?;
    if available != 5 || load_state(conn, "receivers")?.contains(RECEIVERS_STATE) {
        return Ok(());
    }
    let start = std::time::Instant::now();
    let tx = conn.unchecked_transaction()?;
    update_module_variable_users(&tx, None)?;
    let affected: Vec<(String, String)> = tx
        .prepare(
            "SELECT DISTINCT file, caller FROM module_variable_users WHERE repo = ?1 ORDER BY 1, 2",
        )?
        .query_map([REPO_DEFAULT], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if !affected.is_empty() {
        create_batch_scope(&tx, &[])?;
        reset_direct_edges_of_callers(&tx, &affected)?;
        extend_batch_scope(&tx, &affected)?;
        resolve_and_prune_batch_edges(&tx)?;
        drop_batch_scope(&tx)?;
    }
    mark_module_receivers_current(&tx)?;
    tx.commit()?;
    tracing::info!(
        "обновлены вызовы через переменные модулей: {} процедур за {} мс",
        affected.len(),
        start.elapsed().as_millis()
    );
    Ok(())
}

pub(crate) fn mark_module_receivers_current(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM module_variable_state WHERE repo = ?1 AND kind = 'receivers' AND key <> ?2",
        [REPO_DEFAULT, RECEIVERS_STATE],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO module_variable_state(repo,kind,key) VALUES (?1,'receivers',?2)",
        [REPO_DEFAULT, RECEIVERS_STATE],
    )?;
    Ok(())
}

/// Модули-фабрики (`<ключ модуля>\t<ключ функции>\t<отдаёт ли модуль
/// менеджера>`), от которых зависит адрес правила (е) вне файла вызывающего.
fn factory_state(conn: &rusqlite::Connection) -> Result<HashSet<String>> {
    let (qualifiers, _) = factory_functions(conn)?;
    Ok(qualifiers
        .into_iter()
        .flat_map(|(owner, functions)| {
            functions
                .into_iter()
                .map(move |(f, managers)| format!("{owner}\t{f}\t{managers}"))
        })
        .collect())
}

/// Сохранённое состояние вида `kind` (`factory` / `global` / `closed_module`).
pub(crate) fn load_state(conn: &rusqlite::Connection, kind: &str) -> Result<HashSet<String>> {
    let mut st =
        conn.prepare("SELECT key FROM module_variable_state WHERE repo = ?1 AND kind = ?2")?;
    let keys = st
        .query_map(params![REPO_DEFAULT, kind], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(keys)
}

/// В старом индексе ключ фабрики не содержал признака модуля менеджера.
fn factory_capabilities(keys: &HashSet<String>) -> HashMap<&str, bool> {
    keys.iter()
        .map(|key| match key.rsplit_once('\t') {
            Some((factory, "true")) => (factory, true),
            Some((factory, "false")) => (factory, false),
            _ => (key.as_str(), false),
        })
        .collect()
}

pub(crate) fn save_state(
    conn: &rusqlite::Connection,
    kind: &str,
    keys: &HashSet<String>,
) -> Result<()> {
    conn.execute(
        "DELETE FROM module_variable_state WHERE repo = ?1 AND kind = ?2",
        params![REPO_DEFAULT, kind],
    )?;
    let mut ins = conn.prepare(
        "INSERT OR IGNORE INTO module_variable_state (repo, kind, key) VALUES (?1, ?2, ?3)",
    )?;
    for key in keys {
        ins.execute(params![REPO_DEFAULT, kind, key])?;
    }
    Ok(())
}

/// Полное построение `module_variable_users` и `module_variable_state`.
/// Транзакцию открывает сам, если её нет.
pub(crate) fn rebuild_module_variable_index(conn: &rusqlite::Connection) -> Result<()> {
    let t = std::time::Instant::now();
    let own = conn.is_autocommit();
    if own {
        conn.execute("BEGIN", [])?;
    }
    let built = update_module_variable_users(conn, None)
        .and_then(|()| save_state(conn, "factory", &factory_state(conn)?))
        .and_then(|()| save_state(conn, "global", &repository_modules(conn)?.1));
    if own {
        conn.execute(if built.is_ok() { "COMMIT" } else { "ROLLBACK" }, [])?;
    }
    built?;
    tracing::debug!(
        "справочник вызовов фабрики модулей — {} мс",
        t.elapsed().as_millis()
    );
    Ok(())
}

/// Процедуры вне пакета (путь в формате `files.path` и имя), рёбра которых
/// правило (е) должно перерешить, потому что изменилось то, от чего зависит их
/// адрес, а не сам файл. `batch` — изменённые и удалённые `.bsl` пакета; их
/// строки `module_variable_users` пересобираются здесь же.
///
/// - Общий модуль `Имя` в пакете: его экспортные процедуры и единственность
///   метода среди модулей с этим именем. Зависят процедуры с литералом
///   `"Имя"` у фабрики.
/// - Модуль менеджера `Вид.Имя` в пакете: его экспортные процедуры и
///   единственность метода среди модулей менеджера объекта. Зависят
///   процедуры с литералом `"Вид.Имя"` на любом из двух языков.
/// - Появилась или исчезла фабрика: зависят все процедуры, которые зовут её.
///   Изменение только признака менеджера затрагивает вызовы с составным именем.
/// - Изменились экспортные глобальные переменные (правка модуля приложения или
///   внешнего соединения): зависят процедуры, которые кладут результат фабрики
///   в переменную с именем такой глобальной или зовут фабрику квалификатором с
///   этим именем (глобальная переменная заслоняет модуль).
///
/// Правка модуля фабрики, которая набор фабрик не меняет (комментарий), не
/// трогает её пользователей, кроме процедур с литералом имени самого модуля.
/// Отбор с запасом: точная проверка — само правило. Транзакцией не управляет.
pub(crate) fn module_variable_dependents(
    conn: &rusqlite::Connection,
    batch: &[String],
    unchanged_managers: &HashSet<&str>,
) -> Result<Vec<(String, String)>> {
    update_module_variable_users(conn, Some(batch))?;
    let mut names: HashSet<String> = HashSet::new();
    let mut application = false;
    let mut common = false;
    for path in batch {
        if is_application_module(path) {
            application = true;
        } else if let Some(owner) = common_module_name(path) {
            names.insert(name_key(owner));
            common = true;
        } else if !unchanged_managers.contains(path.as_str()) {
            // Литерал в справочнике — как записан: на любом из двух языков.
            for (ru, en, object) in manager_module_readings(path) {
                names.insert(name_key(&format!("{ru}.{object}")));
                names.insert(name_key(&format!("{en}.{object}")));
            }
        }
    }
    let mut owners = HashSet::new();
    let mut manager_owners = HashSet::new();
    if common {
        let (old, new) = (load_state(conn, "factory")?, factory_state(conn)?);
        if old != new {
            let before = factory_capabilities(&old);
            let after = factory_capabilities(&new);
            for key in before.keys().chain(after.keys()) {
                let Some((owner, _)) = key.split_once('\t') else {
                    continue;
                };
                match (before.get(key), after.get(key)) {
                    (Some(a), Some(b)) if a != b => manager_owners.insert(owner.to_owned()),
                    (Some(_), None) | (None, Some(_)) => owners.insert(owner.to_owned()),
                    _ => continue,
                };
            }
            save_state(conn, "factory", &new)?;
        }
    }
    let mut globals: HashSet<String> = HashSet::new();
    if application {
        let (old, new) = (load_state(conn, "global")?, repository_modules(conn)?.1);
        if old != new {
            globals = old.symmetric_difference(&new).cloned().collect();
            save_state(conn, "global", &new)?;
        }
    }
    if names.is_empty() && owners.is_empty() && manager_owners.is_empty() && globals.is_empty() {
        return Ok(Vec::new());
    }
    let batch_files: HashSet<&str> = batch.iter().map(String::as_str).collect();
    let mut dependents: HashSet<(String, String)> = HashSet::new();
    let mut st = conn.prepare(
        "SELECT file, caller, qualifier, literal, variable FROM module_variable_users \
         WHERE repo = ?1",
    )?;
    let mut rows = st.query(params![REPO_DEFAULT])?;
    while let Some(r) = rows.next()? {
        let (file, caller, qualifier, literal, variable): (String, String, String, String, String) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
        let qualifier = qualifier.strip_prefix('@').unwrap_or(&qualifier);
        let depends = literal == "*"
            || names.contains(&literal)
            || owners.contains(qualifier)
            || (qualifier.is_empty() && (!owners.is_empty() || !globals.is_empty()))
            || (literal.contains('.') && manager_owners.contains(qualifier))
            || globals.contains(&variable)
            || globals.contains(qualifier);
        if depends && !batch_files.contains(file.as_str()) {
            dependents.insert((file, caller));
        }
    }
    let mut out: Vec<(String, String)> = dependents.into_iter().collect();
    out.sort();
    Ok(out)
}

/// Правило (е): адрес вызова `Метод` через переменную с общим модулем или
/// модулем менеджера (что в ней лежит — [`flow`]) либо непосредственно
/// через фабрику. Метод должен быть экспортным. Вызовы с одним написанием и
/// разными адресами получают по строке графа на адрес ([`split_site_callee`]).
///
/// Трогает только рёбра без адреса, поэтому адрес, выведенный другими
/// правилами, не меняется. Идёт до правила (д): переменная с общим модулем в
/// модуле формы иначе привязалась бы к одноимённому методу модуля объекта.
/// Транзакцией не управляет.
pub(crate) fn resolve_callee_keys_by_module_variable(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    edges: &mut Vec<Edge>,
) -> Result<()> {
    // Одноточечные вызовы переменных и помеченные вызовы через фабрику.
    let mut by_caller: HashMap<String, Vec<String>> = HashMap::new();
    for e in edges.iter().filter(|e| e.open()) {
        let suits = match e.callee.strip_prefix(RESULT_CALL_PREFIX) {
            Some(call) => call.contains('.'),
            None => e.callee.matches('.').count() == 1,
        };
        if suits {
            by_caller
                .entry(e.caller_key())
                .or_default()
                .push(e.callee.to_string());
        }
    }
    // В полном проходе справочник пользователей фабрик уже построен.
    // Методы, экспортируемые только менеджерами, расширяют чтение тел лишь
    // для процедур с вызовом фабрики. Синтаксически отмеченные вызовы
    // результата фабрики явно несут приёмник и проходят независимо.
    // Для общих модулей сохраняем прежний отбор по экспортным именам.
    if scope == EdgeScope::All {
        let mut exports = conn.prepare(
            "SELECT DISTINCT name, kind FROM exported_procs \
             WHERE repo = ?1 AND kind IN ('common', 'manager')",
        )?;
        let mut common = HashSet::new();
        let mut managers = HashSet::new();
        let mut rows = exports.query(params![REPO_DEFAULT])?;
        while let Some(row) = rows.next()? {
            let names = if row.get::<_, String>(1)? == "common" {
                &mut common
            } else {
                &mut managers
            };
            names.insert(name_key(&row.get::<_, String>(0)?));
        }
        let mut callers = conn.prepare(
            "SELECT DISTINCT file || '::' || caller FROM module_variable_users WHERE repo = ?1",
        )?;
        let factory_callers = callers
            .query_map(params![REPO_DEFAULT], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        by_caller.retain(|caller, callees| {
            let uses_factory = factory_callers.contains(caller);
            callees.retain(|c| {
                c.rsplit_once('.').is_some_and(|(_, m)| {
                    let name = name_key(m);
                    common.contains(&name)
                        || ((uses_factory || c.starts_with(RESULT_CALL_PREFIX))
                            && managers.contains(&name))
                })
            });
            !callees.is_empty()
        });
    }
    if by_caller.is_empty() {
        return Ok(());
    }

    // Тела вызывающих процедур. Порядок соединения задан (`CROSS JOIN`): по
    // файлу, а не по имени процедуры — у типовых имён в `idx_functions_name`
    // тысячи строк. Грубый отбор по подстроке — в Rust (`mentions_factory`): в
    // SQLite `LIKE` и `instr` не сворачивают регистр кириллицы. Точная проверка —
    // в `module_variables`.
    conn.execute_batch(
        "DROP TABLE IF EXISTS temp.tmp_mv_callers;
         CREATE TEMP TABLE tmp_mv_callers(key TEXT PRIMARY KEY);",
    )?;
    {
        let mut ins = conn.prepare("INSERT OR IGNORE INTO tmp_mv_callers(key) VALUES (?1)")?;
        for key in by_caller.keys() {
            ins.execute(params![key])?;
        }
    }
    // Процедуры, тело которых нужно и без слова `ОбщийМодуль`: модуль приходит
    // параметром, из `Вычислить("Имя")` или из местной функции.
    let mut transfers = HashSet::new();
    let mut bare_paths = HashSet::new();
    {
        let mut stmt = conn.prepare(
            "SELECT file, caller, qualifier FROM module_variable_users
             WHERE repo=?1 AND (qualifier IN ('', '=') OR qualifier GLOB '@*')",
        )?;
        let mut rows = stmt.query([REPO_DEFAULT])?;
        while let Some(row) = rows.next()? {
            let path: String = row.get(0)?;
            let caller: String = row.get(1)?;
            if row.get::<_, String>(2)?.is_empty() {
                bare_paths.insert(path);
            } else {
                transfers.insert(format!("{path}::{caller}"));
            }
        }
    }
    let mut bodies: HashMap<String, Option<String>> = HashMap::new();
    {
        let mut st = conn.prepare(
            "SELECT fl.path || '::' || fn.name, fn.body \
             FROM (SELECT DISTINCT substr(key, 1, instr(key, '::') - 1) AS path \
                   FROM tmp_mv_callers) p \
             CROSS JOIN files fl ON fl.path = p.path \
             CROSS JOIN functions fn ON fn.file_id = fl.id \
             WHERE EXISTS (SELECT 1 FROM tmp_mv_callers k \
                           WHERE k.key = fl.path || '::' || fn.name)",
        )?;
        // Отбор сворачивает регистр всего тела, поэтому идёт на всех ядрах;
        // порциями, чтобы тела не лежали в памяти все сразу.
        let mut select = |portion: &mut Vec<(String, Option<String>)>| {
            portion.par_iter_mut().for_each(|(key, body)| {
                if !body
                    .as_deref()
                    .is_some_and(|b| transfers.contains(key) || mentions_factory(b))
                {
                    *body = None;
                }
            });
            for (key, body) in portion.drain(..) {
                // Две процедуры с одним ключом (ветки `#Если`) — какая из них
                // вызывает, не понять; второе тело считается и без подстроки.
                bodies.entry(key).and_modify(|b| *b = None).or_insert(body);
            }
        };
        const PORTION_BYTES: usize = 32 << 20;
        let mut portion: Vec<(String, Option<String>)> = Vec::new();
        let mut bytes = 0usize;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let body: Option<String> = r.get(1)?;
            bytes += body.as_ref().map_or(0, String::len);
            portion.push((r.get(0)?, body));
            if bytes >= PORTION_BYTES {
                select(&mut portion);
                bytes = 0;
            }
        }
        select(&mut portion);
    }
    conn.execute_batch("DROP TABLE IF EXISTS temp.tmp_mv_callers;")?;
    bodies.retain(|_, body| body.is_some());
    if bodies.is_empty() {
        return Ok(());
    }

    // Модули, экспортирующие функцию `ОбщийМодуль`: их имя — допустимый
    // квалификатор, в их коде допустима голая форма.
    let (qualifiers, mut bare_by_path) = factory_functions(conn)?;
    if qualifiers.is_empty()
        && bare_by_path.is_empty()
        && bare_paths.is_empty()
        && transfers.is_empty()
    {
        return Ok(());
    }

    // Переменные модуля (`Перем` вне процедур) по файлам вызывающих.
    let mut module_vars: HashMap<String, HashSet<String>> = HashMap::new();
    {
        let mut st = conn.prepare(
            "SELECT v.name FROM files f JOIN variables v ON v.file_id = f.id WHERE f.path = ?1",
        )?;
        for key in bodies.keys() {
            let path = key.split_once("::").map_or(key.as_str(), |(p, _)| p);
            if module_vars.contains_key(path) {
                continue;
            }
            let names = st
                .query_map(params![path], |r| r.get::<_, String>(0))?
                .map(|n| n.map(|n| name_key(&n)))
                .collect::<rusqlite::Result<HashSet<_>>>()?;
            module_vars.insert(path.to_string(), names);
        }
    }

    let (module_paths, globals) = repository_modules(conn)?;
    let no_functions = HashMap::new();
    let locals = local::Locals::load(conn, &transfers, &module_vars)?;
    let (no_makers, no_readonly) = (HashMap::new(), HashMap::new());
    for path in bare_paths {
        if let Some(shared) = module_vars.get(&path) {
            let ctx = Context {
                qualifiers: &qualifiers,
                bare: bare_by_path.get(&path).unwrap_or(&no_functions),
                module_vars: shared,
                globals: &globals,
                makers: &no_makers,
                readonly: &no_readonly,
            };
            let bare = local::add_wrappers(conn, &path, &ctx)?;
            bare_by_path.insert(path, bare);
        }
    }
    let context = |path: &str| Context {
        qualifiers: &qualifiers,
        bare: bare_by_path.get(path).unwrap_or(&no_functions),
        module_vars: &module_vars[path],
        globals: &globals,
        makers: locals.makers.get(path).unwrap_or(&no_makers),
        readonly: locals.readonly.get(path).unwrap_or(&no_readonly),
    };
    let path_of = |caller: &str| {
        caller
            .split_once("::")
            .map_or(caller, |(p, _)| p)
            .to_string()
    };
    // Разбор тел — на всех ядрах. Передачи переменных между процедурами читают
    // базу, поэтому добираются следом в одном потоке.
    let parsed: Vec<_> = bodies
        .par_iter()
        .map(|(caller, source)| {
            let body = source.as_deref().unwrap_or_default();
            let ctx = context(&path_of(caller));
            (caller, body, receivers(body, &ctx, &by_caller[caller]))
        })
        .collect();
    let mut caller_vars = Vec::new();
    for (caller, body, mut found) in parsed {
        if transfers.contains(caller) {
            let path = path_of(caller);
            let given = local::infer(conn, &path, &lex(body), &context(&path), &by_caller[caller])?;
            for call in &mut found.calls {
                if let Some(module) = given.get(&call.receiver) {
                    call.modules.insert(name_key(module), module.clone());
                }
            }
        }
        if !found.results.is_empty() || found.calls.iter().any(|c| !c.modules.is_empty()) {
            caller_vars.push((caller, found));
        }
    }
    if caller_vars.is_empty() {
        return Ok(());
    }

    // Экспортные процедуры названных модулей: (модуль, метод) по ключу имени →
    // адрес. Модулей с одним именем бывает несколько: общий модуль основы и его
    // копия с кодом в расширении. Адрес есть, если метод экспортирует ровно один
    // из них (#150), — то же правило, что у прямого вызова `Модуль.Метод`.
    let literals: HashSet<String> = caller_vars
        .iter()
        .flat_map(|(_, found)| {
            let calls = found.calls.iter().flat_map(|c| c.modules.keys().cloned());
            calls.chain(found.results.values().map(|m| name_key(m)))
        })
        .collect();
    let mut methods: HashMap<(String, String), Option<String>> = HashMap::new();
    {
        // По пути: `owner` справочника — первый сегмент за `CommonModules/`
        // (общий модуль) или имя объекта (модуль менеджера).
        let mut by_path =
            conn.prepare("SELECT name FROM exported_procs WHERE repo = ?1 AND path = ?2")?;
        for literal in literals {
            let Some(paths) = module_paths.get(&literal) else {
                continue;
            };
            // `CommonModules` в пути дважды: справочник и правило (в) считают
            // модулем другой сегмент, адрес был бы спорным.
            let nested = |path: &String| {
                path.split('/')
                    .filter(|s| s.eq_ignore_ascii_case("CommonModules"))
                    .count()
                    > 1
            };
            if paths.iter().any(nested) {
                continue;
            }
            for path in paths {
                let mut rows = by_path.query(params![REPO_DEFAULT, path])?;
                while let Some(r) = rows.next()? {
                    let name: String = r.get(0)?;
                    methods
                        .entry((literal.clone(), name_key(&name)))
                        .and_modify(|target| *target = None)
                        .or_insert_with(|| Some(format!("{path}::{name}")));
                }
            }
        }
    }

    let address = |module: &str, method: &str| -> Option<&str> {
        let target = methods.get(&(module.to_string(), method.to_string()))?;
        target.as_deref()
    };
    let mut targets: HashMap<&str, HashMap<&str, Target<'_>>> = HashMap::new();
    for (caller, found) in &caller_vars {
        for callee in by_caller.get(*caller).into_iter().flatten() {
            let Some((receiver, method)) = callee.rsplit_once('.') else {
                continue;
            };
            let method = name_key(method);
            let target = if receiver.starts_with(RESULT_CALL_PREFIX) {
                let module = found.results.get(receiver).map(|m| name_key(m));
                module
                    .and_then(|module| address(&module, &method))
                    .map(Target::One)
            } else {
                Target::of(&found.calls, &name_key(receiver), &method, address)
            };
            if let Some(target) = target {
                targets.entry(caller).or_default().insert(callee, target);
            }
        }
    }
    if targets.is_empty() {
        return Ok(());
    }
    let added: Vec<Edge> = edges
        .par_iter_mut()
        .filter(|e| e.open())
        .flat_map_iter(|e| {
            let key = e.caller_key();
            let target = targets.get(key.as_str()).and_then(|c| c.get(&*e.callee));
            match target {
                None => Vec::new(),
                Some(Target::One(address)) => {
                    e.key = Some((*address).into());
                    Vec::new()
                }
                Some(Target::PerPlace(places)) => {
                    e.fate = Fate::Dropped;
                    let row = |(address, (module, lines)): (&&str, &Place<'_>)| {
                        e.addressed(&site_callee(&e.callee, module, lines), address)
                    };
                    places.iter().map(row).collect()
                }
            }
        })
        .collect();
    tracing::debug!(
        "вызовы модулей через фабрику: с несколькими адресами — {} строк",
        added.len()
    );
    edges.extend(added);
    Ok(())
}

/// Модуль, как записан в литерале, и строки вызовов, которые в него ведут.
type Place<'a> = (&'a str, std::collections::BTreeSet<usize>);

/// Куда ведут вызовы `Приёмник.Метод` одной процедуры.
enum Target<'a> {
    /// Все — в одну процедуру.
    One(&'a str),
    /// В разные или не все известны: адрес → место.
    PerPlace(std::collections::BTreeMap<&'a str, Place<'a>>),
}

impl<'a> Target<'a> {
    fn of(
        calls: &'a [ReceiverCall],
        receiver: &str,
        method: &str,
        address: impl Fn(&str, &str) -> Option<&'a str>,
    ) -> Option<Self> {
        let mut places: std::collections::BTreeMap<&str, Place<'_>> = Default::default();
        let mut everywhere = true;
        for call in calls
            .iter()
            .filter(|c| c.receiver == receiver && c.method == method)
        {
            let mut known = false;
            for (module, name) in &call.modules {
                if let Some(address) = address(module, method) {
                    let place = places
                        .entry(address)
                        .or_insert_with(|| (name, Default::default()));
                    place.1.insert(call.line);
                    known = true;
                }
            }
            everywhere &= known;
        }
        match places.keys().next() {
            None => None,
            Some(address) if everywhere && places.len() == 1 => Some(Target::One(address)),
            Some(_) => Some(Target::PerPlace(places)),
        }
    }
}
