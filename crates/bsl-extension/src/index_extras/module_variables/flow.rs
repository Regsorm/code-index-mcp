//! Что лежит в переменной в каждой точке процедуры.
//!
//! Одну переменную БСП использует для разных модулей подряд
//! (`Модуль = ОбщийМодуль("А"); Модуль.Ф(); Модуль = ОбщийМодуль("Б"); Модуль.Ф();`),
//! поэтому адрес даёт присваивание, которое доходит до вызова, а не набор всех
//! присваиваний. Ветки `Если` и `#Если`, циклы и `Попытка` складываются: до вызова
//! доходят значения каждой. Модуль, дошедший хотя бы по одной ветке, — вызываемый.

use std::collections::BTreeMap;

use super::local::local_call;
use super::*;

/// Методы коллекций платформы, которыми модуль кладут в структуру или массив.
const COLLECTION_WRITES: [&str; 4] = ["вставить", "insert", "добавить", "add"];

/// Значения переменной в точке: ключ имени модуля → имя, как записано. Нет ни
/// одного — модуля в ней нет или он неизвестен.
#[derive(Clone, Default, PartialEq, Debug)]
pub(super) struct Value {
    pub(super) modules: BTreeMap<String, String>,
    /// Сюда доходит и значение, о котором ничего не известно.
    pub(super) unknown: bool,
}

impl Value {
    fn unknown() -> Self {
        Value {
            unknown: true,
            ..Self::default()
        }
    }

    fn module(name: String) -> Self {
        Value {
            modules: BTreeMap::from([(name_key(&name), name)]),
            unknown: false,
        }
    }

    fn join(&mut self, other: &Value) {
        for (key, name) in &other.modules {
            self.modules
                .entry(key.clone())
                .or_insert_with(|| name.clone());
        }
        self.unknown |= other.unknown;
    }
}

/// Переменные в точке. `None` — сюда управление не доходит (после `Возврат`).
type State = Option<HashMap<String, Value>>;

fn join(into: &mut State, other: &State) {
    let Some(other) = other else { return };
    let Some(vars) = into else {
        *into = Some(other.clone());
        return;
    };
    for (name, value) in other {
        vars.entry(name.clone()).or_default().join(value);
    }
}

enum Block {
    /// `Если` или `#Если`: состояние перед очередной веткой и сумма пройденных.
    Branch {
        directive: bool,
        before: State,
        done: State,
        otherwise: bool,
    },
    /// Начало цикла и состояние, с которым он начинается: сумма входа и концов тела.
    Loop {
        start: usize,
        entry: State,
        left: State,
    },
    /// Всё, что могло быть в переменных, когда возникло исключение.
    Attempt { seen: State, handler: bool },
}

/// Значения переменных в местах, где они прочитаны: номер лексемы → значение.
pub(super) type Reads = HashMap<usize, Value>;

/// Сколько раз тело цикла проходится заново. Набор модулей только растёт, и на
/// живом коде хватает двух проходов.
const LOOP_PASSES: usize = 64;

enum Stop {
    /// Структуру не разобрать (`Перейти`, ветка `#Если` рвёт блок): остаётся
    /// сумма всех присваиваний процедуры.
    Unstructured,
    /// Разобрать нельзя и присваивания: оператор разорван директивой.
    Torn,
}

pub(super) fn reads(
    lx: &[Token],
    context: &Context<'_>,
    shadowed: &HashSet<&str>,
    readonly_args: &HashSet<usize>,
) -> Reads {
    let walker = Walker {
        lx,
        context,
        shadowed,
        readonly_args,
        shared: shared_names(lx, context),
    };
    match walker.structured() {
        Ok(reads) => reads,
        Err(Stop::Unstructured) => walker.flat(),
        Err(Stop::Torn) => Reads::new(),
    }
}

/// Переменные модуля и глобальные: их может переприсвоить другая процедура.
/// Свой параметр или своя `Перем` закрывает их; `Перем` под `#Если` — нет.
fn shared_names<'a>(lx: &[Token], context: &Context<'a>) -> HashSet<&'a str> {
    let mut own: HashSet<&str> = parameters(lx).into_iter().collect();
    let (mut depth, mut i) = (0usize, 0);
    while i < lx.len() {
        match &lx[i] {
            Token::Directive(Directive::If) => depth += 1,
            Token::Directive(Directive::EndIf) => depth = depth.saturating_sub(1),
            Token::Word(w) if DECLARATION_WORDS.contains(&w.as_str()) && statement_start(lx, i) => {
                while let Some(name) = word(lx, i + 1) {
                    if depth == 0 {
                        own.insert(name);
                    }
                    i += 2;
                    if word(lx, i).is_some_and(|w| EXPORT_WORDS.contains(&w)) {
                        i += 1;
                    }
                    if !sym(lx, i, ',') {
                        break;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    context
        .module_vars
        .iter()
        .chain(context.globals)
        .map(String::as_str)
        .filter(|name| !own.contains(name))
        .collect()
}

/// Имена параметров из заголовка процедуры.
fn parameters(lx: &[Token]) -> Vec<&str> {
    // Перед заголовком — только директивы компиляции и перехват: `&Вместо("Имя")`.
    let header = lx.iter().take(32).position(|t| {
        matches!(t, Token::Word(w) if ["процедура", "procedure", "функция", "function"].contains(&w.as_str()))
    });
    let Some(open) = header.map(|h| h + 2).filter(|&i| sym(lx, i, '(')) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for i in open + 1..lx.len() {
        if sym(lx, i, ')') {
            break;
        }
        let first = sym(lx, i - 1, '(')
            || sym(lx, i - 1, ',')
            || matches!(word(lx, i - 1), Some("знач" | "val"));
        match word(lx, i) {
            Some("знач" | "val") => {}
            Some(name) if first => out.push(name),
            _ => {}
        }
    }
    out
}

struct Walker<'a> {
    lx: &'a [Token],
    context: &'a Context<'a>,
    shadowed: &'a HashSet<&'a str>,
    readonly_args: &'a HashSet<usize>,
    shared: HashSet<&'a str>,
}

/// Что делает с переменной лексема-имя.
enum Use {
    Assign(Value),
    /// Начальное `Неопределено`: модуля нет, и это не чужое значение.
    Reset,
    Read,
    /// Передана по ссылке: после вызова значение неизвестно.
    Lend,
}

impl Walker<'_> {
    fn start(&self) -> HashMap<String, Value> {
        parameters(self.lx)
            .into_iter()
            .map(|name| (name.to_string(), Value::unknown()))
            .collect()
    }

    /// Что даёт правая часть присваивания, начинающаяся с лексемы `j`; `vars` —
    /// переменные перед ним.
    fn assigned(&self, j: usize, vars: &dyn Fn(&str) -> Option<Value>) -> Option<Value> {
        let lx = self.lx;
        let Context {
            qualifiers,
            bare,
            makers,
            ..
        } = *self.context;
        if let Some(name) = module_literal(lx, j, qualifiers, self.shadowed, bare) {
            return Some(Value::module(name));
        }
        if let Some(name) = evaluated_module(lx, j).filter(|_| statement_end(lx, j + 4)) {
            return Some(Value::module(name.to_owned()));
        }
        let source = word(lx, j)?;
        if sym(lx, j + 1, '(') {
            let names = makers.get(source)?;
            let whole = sym(lx, j + 2, ')') && statement_end(lx, j + 3);
            return whole.then(|| {
                let mut value = Value::default();
                for name in names {
                    value.join(&Value::module(name.clone()));
                }
                value
            });
        }
        // Сама фабрика тоже бывает в переменной: `О = Вычислить("ОбщегоНазначения")`.
        if !sym(lx, j + 1, '.') {
            return None;
        }
        let holder = vars(source)?;
        let factories = holder.modules.keys().filter_map(|key| qualifiers.get(key));
        let mut names = factories.filter_map(|functions| factory_literal(lx, j + 2, functions));
        names.next().map(Value::module)
    }

    /// Оставляет ли вызов со скобкой `open` прежнее значение в аргументе `i`:
    /// местная процедура этот параметр не меняет, а методы коллекций платформы
    /// аргументов не меняют никогда.
    fn keeps(&self, open: usize, i: usize) -> bool {
        let lx = self.lx;
        if sym(lx, open.wrapping_sub(2), '.') {
            return word(lx, open - 1).is_some_and(|m| COLLECTION_WRITES.contains(&m));
        }
        let Some(positions) = local_call(lx, open).and_then(|f| self.context.readonly.get(f))
        else {
            return false;
        };
        let (mut depth, mut position) = (0usize, 0usize);
        for t in &lx[open + 1..i] {
            match t {
                Token::Sym('(' | '[') => depth += 1,
                Token::Sym(')' | ']') => depth = depth.saturating_sub(1),
                Token::Sym(',') if depth == 0 => position += 1,
                _ => {}
            }
        }
        depth == 0 && positions.contains(&position)
    }

    fn usage(
        &self,
        i: usize,
        name: &str,
        call: Option<usize>,
        vars: &dyn Fn(&str) -> Option<Value>,
    ) -> Use {
        let lx = self.lx;
        if word(lx, i.wrapping_sub(1)).is_some_and(|p| LOOP_VARIABLE_WORDS.contains(&p)) {
            return Use::Assign(Value::unknown());
        }
        if sym(lx, i + 1, '=') && statement_start(lx, i) {
            if matches!(word(lx, i + 2), Some("неопределено" | "undefined"))
                && statement_end(lx, i + 3)
            {
                return Use::Reset;
            }
            let value = self
                .assigned(i + 2, vars)
                .filter(|_| !self.shared.contains(name));
            return Use::Assign(value.unwrap_or_else(Value::unknown));
        }
        let argument = (sym(lx, i.wrapping_sub(1), '(') || sym(lx, i.wrapping_sub(1), ','))
            && (sym(lx, i + 1, ')') || sym(lx, i + 1, ','));
        let by_ref = call.is_some_and(|open| by_ref_call(lx, open) && !self.keeps(open, i));
        if argument && by_ref && !self.readonly_args.contains(&i) {
            Use::Lend
        } else {
            Use::Read
        }
    }

    fn structured(&self) -> Result<Reads, Stop> {
        let lx = self.lx;
        let mut state: State = Some(self.start());
        let mut reads = Reads::new();
        let mut blocks: Vec<Block> = Vec::new();
        // Открытые скобки.
        let mut parens: Vec<usize> = Vec::new();
        // `Возврат`, `Прервать` и подобные: до конца оператора код ещё выполняется.
        let mut leaving = false;
        let mut passes = 0usize;
        let mut i = 0;
        while i < lx.len() {
            let at = i;
            i += 1;
            let ends = match &lx[at] {
                Token::Sym(';') | Token::Directive(_) => true,
                Token::Word(w) => {
                    BLOCK_END_WORDS.contains(&w.as_str()) && !sym(lx, at.wrapping_sub(1), '.')
                }
                _ => false,
            };
            if leaving && ends {
                (state, leaving) = (None, false);
            }
            let w = match &lx[at] {
                Token::Sym('(') => {
                    parens.push(at);
                    continue;
                }
                Token::Sym(')') => {
                    parens.pop();
                    continue;
                }
                Token::Directive(kind) => {
                    if !directive_between_statements(lx, at) {
                        return Err(Stop::Torn);
                    }
                    match kind {
                        Directive::If => blocks.push(Block::Branch {
                            directive: true,
                            before: state.clone(),
                            done: None,
                            otherwise: false,
                        }),
                        Directive::ElseIf | Directive::Else => {
                            let last = *kind == Directive::Else;
                            next_branch(&mut blocks, &mut state, true, last)?;
                        }
                        Directive::EndIf => end_branches(&mut blocks, &mut state, true)?,
                        // Код под `#Удаление` в расширении исключён.
                        Directive::Delete => {
                            while i < lx.len() && lx[i] != Token::Directive(Directive::EndDelete) {
                                i += 1;
                            }
                        }
                        Directive::EndDelete | Directive::Insert => {}
                    }
                    continue;
                }
                Token::Word(w) => w.as_str(),
                Token::Sym('#') => return Err(Stop::Torn),
                _ => continue,
            };
            if sym(lx, at.wrapping_sub(1), '.') {
                continue;
            }
            match w {
                "если" | "if" => blocks.push(Block::Branch {
                    directive: false,
                    before: None,
                    done: None,
                    otherwise: false,
                }),
                // Условие уже вычислено и могло изменить переменные.
                "тогда" | "then" => {
                    if let Some(Block::Branch {
                        directive: false,
                        before,
                        ..
                    }) = blocks.last_mut()
                    {
                        *before = state.clone();
                    }
                }
                "иначеесли" | "elsif" | "elseif" => {
                    next_branch(&mut blocks, &mut state, false, false)?;
                }
                "иначе" | "else" => next_branch(&mut blocks, &mut state, false, true)?,
                "конецесли" | "endif" => end_branches(&mut blocks, &mut state, false)?,
                "для" | "for" | "пока" | "while" => blocks.push(Block::Loop {
                    start: at,
                    entry: state.clone(),
                    left: None,
                }),
                "конеццикла" | "enddo" => {
                    let Some(Block::Loop { start, entry, left }) = blocks.pop() else {
                        return Err(Stop::Unstructured);
                    };
                    let mut again = entry.clone();
                    join(&mut again, &state);
                    join(&mut again, &left);
                    if again != entry {
                        passes += 1;
                        if passes > LOOP_PASSES {
                            return Err(Stop::Unstructured);
                        }
                        blocks.push(Block::Loop {
                            start,
                            entry: again.clone(),
                            left,
                        });
                        i = start + 1;
                    }
                    state = again;
                }
                "попытка" | "try" => blocks.push(Block::Attempt {
                    seen: state.clone(),
                    handler: false,
                }),
                "исключение" | "except" => {
                    let Some(Block::Attempt { seen, handler }) = blocks.last_mut() else {
                        return Err(Stop::Unstructured);
                    };
                    // До обработчика доходит любое состояние попытки, дальше — ещё и её конец.
                    std::mem::swap(seen, &mut state);
                    *handler = true;
                }
                "конецпопытки" | "endtry" => {
                    let Some(Block::Attempt { seen, handler }) = blocks.pop() else {
                        return Err(Stop::Unstructured);
                    };
                    if handler {
                        join(&mut state, &seen);
                    }
                }
                "возврат" | "return" | "вызватьисключение" | "raise" => {
                    leaving = true
                }
                "прервать" | "break" | "продолжить" | "continue" => {
                    let around = blocks.iter_mut().rev().find_map(|b| match b {
                        Block::Loop { left, .. } => Some(left),
                        _ => None,
                    });
                    if let Some(left) = around {
                        join(left, &state);
                    }
                    leaving = true;
                }
                "перейти" | "goto" => return Err(Stop::Unstructured),
                w if EXECUTE_WORDS.contains(&w) => {
                    // Значение одного имени ничего не меняет.
                    if evaluated_module(lx, at).is_some() {
                        continue;
                    }
                    // Исполняемый текст может изменить любую переменную.
                    for value in state.iter_mut().flat_map(HashMap::values_mut) {
                        *value = Value::unknown();
                    }
                }
                name => {
                    let known = |name: &str| state.as_ref()?.get(name).cloned();
                    let usage = self.usage(at, name, parens.last().copied(), &known);
                    let Some(vars) = &mut state else { continue };
                    match usage {
                        Use::Assign(value) => {
                            vars.insert(name.to_string(), value);
                        }
                        Use::Reset => {
                            vars.remove(name);
                        }
                        Use::Read | Use::Lend => {
                            if let Some(value) = vars.get(name).filter(|v| !v.modules.is_empty()) {
                                // Тело цикла проходится повторно с тем, что дошло с его конца.
                                reads.entry(at).or_default().join(value);
                                if matches!(usage, Use::Lend) {
                                    vars.insert(name.to_string(), Value::unknown());
                                }
                            }
                            continue;
                        }
                    }
                    // Исключение может возникнуть сразу после присваивания.
                    for block in &mut blocks {
                        if let Block::Attempt {
                            seen,
                            handler: false,
                        } = block
                        {
                            join(seen, &state);
                        }
                    }
                }
            }
        }
        if blocks.is_empty() {
            Ok(reads)
        } else {
            Err(Stop::Unstructured)
        }
    }

    /// Порядок выполнения неизвестен: до каждого чтения доходят все присваивания
    /// процедуры. Переменная, которую могли изменить незаметно, адреса не получает.
    fn flat(&self) -> Reads {
        let lx = self.lx;
        let mut values: HashMap<&str, Value> = HashMap::new();
        let mut changed: HashSet<&str> = HashSet::new();
        let mut found: Vec<(usize, &str)> = Vec::new();
        let mut parens: Vec<usize> = Vec::new();
        for (i, token) in lx.iter().enumerate() {
            match token {
                Token::Sym('(') => parens.push(i),
                Token::Sym(')') => {
                    parens.pop();
                }
                Token::Sym('#') => return Reads::new(),
                Token::Directive(_) if !directive_between_statements(lx, i) => {
                    return Reads::new();
                }
                Token::Word(w) if !sym(lx, i.wrapping_sub(1), '.') => {
                    if EXECUTE_WORDS.contains(&w.as_str()) {
                        if evaluated_module(lx, i).is_some() {
                            continue;
                        }
                        return Reads::new();
                    }
                    match self.usage(i, w, parens.last().copied(), &|_| None) {
                        Use::Assign(value) => values.entry(w).or_default().join(&value),
                        Use::Reset => {}
                        Use::Read => found.push((i, w)),
                        Use::Lend => {
                            changed.insert(w);
                        }
                    }
                }
                _ => {}
            }
        }
        found
            .into_iter()
            .filter(|(_, name)| !changed.contains(name))
            .filter_map(|(i, name)| Some((i, values.get(name)?.clone())))
            .filter(|(_, value)| !value.modules.is_empty())
            .collect()
    }
}

/// Открывает ли скобка `open` вызов: его аргументы передаются по ссылке, а у
/// конструктора `Новый Тип(…)` — нет.
fn by_ref_call(lx: &[Token], open: usize) -> bool {
    word(lx, open.wrapping_sub(1)).is_some()
        && !word(lx, open.wrapping_sub(2)).is_some_and(|p| NEW_WORDS.contains(&p))
}

/// Стоит ли директива между операторами. Посреди оператора она выбирает его
/// части, и присваивание по лексемам не прочитать.
fn directive_between_statements(lx: &[Token], i: usize) -> bool {
    let after = match i.checked_sub(1).map(|p| &lx[p]) {
        None | Some(Token::Directive(_)) => true,
        Some(Token::Sym(c)) => matches!(c, ';' | ')' | ':'),
        Some(Token::Word(w)) => {
            STATEMENT_START_WORDS.contains(&w.as_str()) || BLOCK_END_WORDS.contains(&w.as_str())
        }
        Some(Token::Str(_)) => false,
    };
    let before = match lx.get(i + 1) {
        Some(Token::Sym(c)) => matches!(c, ';' | '~'),
        Some(Token::Str(_)) => false,
        _ => true,
    };
    after && before
}

fn next_branch(
    blocks: &mut [Block],
    state: &mut State,
    of_directive: bool,
    last: bool,
) -> Result<(), Stop> {
    match blocks.last_mut() {
        Some(Block::Branch {
            directive,
            before,
            done,
            otherwise,
        }) if *directive == of_directive => {
            join(done, state);
            *otherwise |= last;
            *state = before.clone();
            Ok(())
        }
        _ => Err(Stop::Unstructured),
    }
}

fn end_branches(
    blocks: &mut Vec<Block>,
    state: &mut State,
    of_directive: bool,
) -> Result<(), Stop> {
    match blocks.pop() {
        Some(Block::Branch {
            directive,
            before,
            mut done,
            otherwise,
        }) if directive == of_directive => {
            join(&mut done, state);
            if !otherwise {
                join(&mut done, &before);
            }
            *state = done;
            Ok(())
        }
        _ => Err(Stop::Unstructured),
    }
}
