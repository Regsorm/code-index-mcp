//! Local module factories and one-hop calls into private routines.
//! Only simple arguments are candidates. The graph stores one address per
//! caller/receiver, so every call site must agree on the target.

use super::*;

#[derive(Default)]
pub(super) struct LocalNames(HashMap<String, HashMap<String, Option<String>>>);

impl LocalNames {
    pub(super) fn lookup(
        &mut self,
        conn: &rusqlite::Connection,
        path: &str,
        target: &str,
    ) -> Result<Option<&str>> {
        if !self.0.contains_key(path) {
            let mut names = HashMap::new();
            let mut stmt = conn.prepare_cached(
                "SELECT fn.name FROM files f JOIN functions fn ON f.id = fn.file_id WHERE f.path = ?1"
            )?;
            let mut rows = stmt.query([path])?;
            while let Some(row) = rows.next()? {
                let name: String = row.get(0)?;
                names
                    .entry(name_key(&name))
                    .and_modify(|v| *v = None)
                    .or_insert(Some(name));
            }
            self.0.insert(path.to_owned(), names);
        }
        Ok(self.0[path].get(target).and_then(Option::as_deref))
    }
}

/// Add the destination as a dependent of the same factory and literal.
/// '@' cannot start a BSL identifier. It separates these rows from calls
/// made by the destination itself, including calls to a local factory.
pub(super) fn possible_transfers<'a>(
    lx: &'a [Token],
    factories: &'a [FactoryCall],
) -> Vec<(&'a str, &'a FactoryCall)> {
    let mut vars: HashMap<&str, Vec<_>> = HashMap::new();
    for call in factories {
        if !call.variable.is_empty() && !call.literal.is_empty() && !call.literal.contains('.') {
            vars.entry(&call.variable).or_default().push(call);
        }
    }
    let mut out = Vec::new();
    if vars.is_empty() {
        return out;
    }
    let mut stack = Vec::new();
    for (i, t) in lx.iter().enumerate() {
        match t {
            Token::Sym('(') => stack.push(i),
            Token::Sym(')') => {
                stack.pop();
            }
            Token::Word(w)
                if vars.contains_key(w.as_str())
                    && matches!(lx.get(i.wrapping_sub(1)), Some(Token::Sym('(' | ',')))
                    && matches!(lx.get(i + 1), Some(Token::Sym(')' | ','))) =>
            {
                if let Some(&open) = stack.last() {
                    if let Some(target) = local_call(lx, open) {
                        out.extend(vars[w.as_str()].iter().map(|&call| (target, call)));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Что известно о местных процедурах, по файлам.
#[derive(Default)]
pub(super) struct Locals {
    pub(super) makers: HashMap<String, HashMap<String, Vec<String>>>,
    pub(super) readonly: HashMap<String, HashMap<String, HashSet<usize>>>,
}

impl Locals {
    /// `keys` — `<путь>::<процедура>`; берутся только файлы из `paths`.
    pub(super) fn load(
        conn: &rusqlite::Connection,
        keys: &HashSet<String>,
        paths: &HashMap<String, HashSet<String>>,
    ) -> Result<Self> {
        let mut out = Self::default();
        let mut bodies = conn.prepare(
            "SELECT fn.body FROM files f CROSS JOIN functions fn ON fn.file_id = f.id \
             WHERE f.path = ?1 AND +fn.name = ?2",
        )?;
        for key in keys {
            let Some((path, name)) = key.split_once("::") else {
                continue;
            };
            if !paths.contains_key(path) {
                continue;
            }
            let bodies = bodies
                .query_map([path, name], |r| r.get::<_, Option<String>>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            // Две процедуры с одним именем (ветки `#Если`) — какая из них вызывается, не понять.
            let [Some(body)] = bodies.as_slice() else {
                continue;
            };
            let tokens = lex(body);
            if let Some(modules) = made_modules(&tokens) {
                let makers = out.makers.entry(path.to_owned()).or_default();
                makers.insert(name_key(name), modules);
            }
            let kept = unchanged_parameters(&tokens);
            if !kept.is_empty() {
                let readonly = out.readonly.entry(path.to_owned()).or_default();
                readonly.insert(name_key(name), kept);
            }
        }
        Ok(out)
    }
}

/// Параметры в заголовке: имя, есть ли `Знач`, и лексема за закрывающей скобкой.
fn header(lx: &[Token]) -> Option<(Vec<(&str, bool)>, usize)> {
    let at = lx.iter().take(32).position(|t| {
        matches!(t, Token::Word(w) if ["процедура", "procedure", "функция", "function"].contains(&w.as_str()))
    })?;
    let open = Some(at + 2).filter(|&i| sym(lx, i, '('))?;
    let close = open + lx[open..].iter().position(|t| *t == Token::Sym(')'))?;
    let mut out = Vec::new();
    if close > open + 1 {
        for part in lx[open + 1..close].split(|t| *t == Token::Sym(',')) {
            let by_value = matches!(word(part, 0), Some("знач" | "val"));
            out.push((word(part, usize::from(by_value))?, by_value));
        }
    }
    Some((out, close + 1))
}

/// Номера параметров, которые процедура вызывающему не меняет: `Знач` или нет ни
/// присваивания, ни передачи дальше по ссылке.
fn unchanged_parameters(lx: &[Token]) -> HashSet<usize> {
    let Some((parameters, start)) = header(lx) else {
        return HashSet::new();
    };
    let body = &lx[start..];
    let code = |i: usize| !sym(body, i.wrapping_sub(1), '.');
    let executes = (0..body.len()).any(|i| {
        code(i)
            && word(body, i).is_some_and(|w| EXECUTE_WORDS.contains(&w))
            && evaluated_module(body, i).is_none()
    });
    let changed = |name: &str| {
        (0..body.len()).any(|i| {
            if word(body, i) != Some(name) || !code(i) {
                return false;
            }
            let before = word(body, i.wrapping_sub(1));
            let argument = (sym(body, i.wrapping_sub(1), '(') || sym(body, i.wrapping_sub(1), ','))
                && (sym(body, i + 1, ')') || sym(body, i + 1, ','));
            let type_check = sym(body, i.wrapping_sub(1), '(')
                && !sym(body, i.wrapping_sub(3), '.')
                && matches!(word(body, i.wrapping_sub(2)), Some("типзнч" | "typeof"));
            before.is_some_and(|p| LOOP_VARIABLE_WORDS.contains(&p))
                || sym(body, i + 1, '=') && statement_start(body, i)
                || argument && !type_check
        })
    };
    let kept = |(name, by_value): &(&str, bool)| *by_value || !executes && !changed(name);
    let numbered = parameters.iter().enumerate();
    numbered
        .filter(|(_, p)| kept(p))
        .map(|(position, _)| position)
        .collect()
}

/// Модули, которые возвращает функция без параметров: каждый её `Возврат` —
/// `Вычислить("Имя")`.
pub(super) fn made_modules(lx: &[Token]) -> Option<Vec<String>> {
    let (parameters, start) = header(lx)?;
    if !parameters.is_empty() {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    for i in start..lx.len() {
        if !matches!(word(lx, i), Some("возврат" | "return")) || sym(lx, i - 1, '.') {
            continue;
        }
        let name = evaluated_module(lx, i + 1).filter(|_| statement_end(lx, i + 5))?;
        if !out.iter().any(|known| known == name) {
            out.push(name.to_owned());
        }
    }
    (!out.is_empty()).then_some(out)
}

pub(super) fn local_call(lx: &[Token], open: usize) -> Option<&str> {
    let i = open.checked_sub(1)?;
    let prev = i.wrapping_sub(1);
    if sym(lx, prev, '.')
        || matches!(
            word(lx, prev),
            Some("новый" | "new" | "процедура" | "procedure" | "функция" | "function")
        )
    {
        return None;
    }
    word(lx, i)
}

/// Возвращает ли местная функция `ОбщийМодуль(Имя)` общий модуль с этим именем:
/// через известную фабрику или `Вычислить(Имя)`. Автономные обработки БСП
/// проверяют имя и тип по-разному, поэтому сверяется не текст, а то, что функция
/// возвращает и что попадает в возвращаемую переменную. Одного имени функции мало.
fn wrapper(lx: &[Token], ctx: &Context<'_>, evaluators: &HashSet<String>) -> bool {
    let header = lx
        .iter()
        .take(32)
        .position(|t| matches!(t, Token::Word(w) if w == "функция" || w == "function"));
    let Some(lx) = header.map(|h| &lx[h..]).filter(|lx| sym(lx, 2, '(')) else {
        return false;
    };
    let arg = 3 + usize::from(matches!(word(lx, 3), Some("знач" | "val")));
    let Some(param) = word(lx, arg).filter(|_| sym(lx, arg + 1, ')')) else {
        return false;
    };
    let body = &lx[arg + 2..];
    let outer = |name: &str| ctx.module_vars.contains(name) || ctx.globals.contains(name);
    // Выражение с лексемы `i` до конца оператора: модуль по имени из параметра.
    let module_at = |i: usize| {
        let eval = word(body, i).is_some_and(|w| {
            EVALUATE_WORDS.contains(&w) || evaluators.contains(w) && sym(body, i + 1, '(')
        });
        let call = match (eval, word(body, i), word(body, i + 2)) {
            (true, ..) => i + 1,
            (false, Some(q), Some(f))
                if sym(body, i + 1, '.')
                    && q != param
                    && !outer(q)
                    && ctx.qualifiers.get(q).is_some_and(|fs| fs.contains_key(f)) =>
            {
                i + 3
            }
            _ => return false,
        };
        sym(body, call, '(')
            && word(body, call + 1) == Some(param)
            && sym(body, call + 2, ')')
            && statement_end(body, call + 3)
    };
    let nothing_at = |i: usize| {
        matches!(word(body, i), Some("неопределено" | "undefined")) && statement_end(body, i + 1)
    };
    let mut returned: HashSet<&str> = HashSet::new();
    let mut found = false;
    for i in (0..body.len()).filter(|&i| !sym(body, i.wrapping_sub(1), '.')) {
        match word(body, i) {
            Some("возврат" | "return") => match word(body, i + 1) {
                _ if module_at(i + 1) => found = true,
                _ if nothing_at(i + 1) => {}
                Some(name) if name != param && !outer(name) && statement_end(body, i + 2) => {
                    returned.insert(name);
                }
                _ => return false,
            },
            Some("выполнить" | "execute") => return false,
            Some(name) if name == param && sym(body, i + 1, '=') && statement_start(body, i) => {
                return false;
            }
            _ => {}
        }
    }
    for i in (0..body.len()).filter(|&i| !sym(body, i.wrapping_sub(1), '.')) {
        if !word(body, i).is_some_and(|w| returned.contains(w)) {
            continue;
        }
        let loop_variable =
            word(body, i.wrapping_sub(1)).is_some_and(|p| LOOP_VARIABLE_WORDS.contains(&p));
        if sym(body, i + 1, '=') && statement_start(body, i) {
            if module_at(i + 2) {
                found = true;
            } else if !nothing_at(i + 2) {
                return false;
            }
        } else if loop_variable
            || (sym(body, i.wrapping_sub(1), '(') || sym(body, i.wrapping_sub(1), ','))
                && !matches!(word(body, i.wrapping_sub(2)), Some("типзнч" | "typeof"))
        {
            // Чужая процедура могла подменить переменную.
            return false;
        }
    }
    found
}

pub(super) fn add_wrappers(
    conn: &rusqlite::Connection,
    path: &str,
    ctx: &Context<'_>,
) -> Result<HashMap<String, bool>> {
    let mut stmt = conn.prepare_cached(
        "SELECT fn.name,fn.body FROM files f CROSS JOIN functions fn ON fn.file_id=f.id
         WHERE f.path=?1 AND (fn.name GLOB '[Оо][Бб]*[лЛ][ьЬ]' OR fn.name LIKE 'CommonModule'
            OR fn.name GLOB '[Вв][Ыы][Чч][Ии][Сс]*' OR fn.name LIKE 'eval%')",
    )?;
    // Местная обёртка над `Вычислить`: `ВычислитьВыражение(Имя)`.
    let mut evaluators: HashSet<String> = HashSet::new();
    let mut rows = stmt.query([path])?;
    while let Some(row) = rows.next()? {
        let function = name_key(&row.get::<_, String>(0)?);
        let source: Option<String> = row.get(1)?;
        if !FACTORY_KEYS.contains(&function.as_str())
            && source.is_some_and(|s| wrapper(&lex(&s), ctx, &HashSet::new()))
        {
            evaluators.insert(function);
        }
    }
    drop(rows);
    let mut rows = stmt.query([path])?;
    let mut found = HashMap::new();
    while let Some(row) = rows.next()? {
        let function = name_key(&row.get::<_, String>(0)?);
        if FACTORY_KEYS.contains(&function.as_str()) && !ctx.bare.contains_key(&function) {
            let source: Option<String> = row.get(1)?;
            let valid = source.is_some_and(|s| wrapper(&lex(&s), ctx, &evaluators));
            found
                .entry(function)
                .and_modify(|v| *v = false)
                .or_insert(valid);
        }
    }
    let mut bare = ctx.bare.clone();
    for (key, valid) in found {
        if valid {
            bare.insert(key, false);
        }
    }
    Ok(bare)
}

/// Locate the selected argument at *every* occurrence, including nested
/// calls. Reject missing, omitted and computed arguments.
fn actuals(lx: &[Token], target: &str, position: usize) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    for (i, t) in lx.iter().enumerate() {
        if *t != Token::Sym('(') || local_call(lx, i) != Some(target) {
            continue;
        }
        let (mut depth, mut pos, mut start) = (0, 0, i + 1);
        let mut found = false;
        for (j, tok) in lx.iter().enumerate().skip(start) {
            match tok {
                Token::Sym('(' | '[') => depth += 1,
                Token::Sym(')' | ']') if depth > 0 => depth -= 1,
                Token::Sym(',' | ')') if depth == 0 => {
                    if pos == position {
                        if j != start + 1 || word(lx, start).is_none() {
                            return None;
                        }
                        out.push(start);
                        found = true;
                        break;
                    }
                    if *tok == Token::Sym(')') {
                        return None;
                    }
                    pos += 1;
                    start = j + 1;
                }
                _ => {}
            }
        }
        if !found {
            return None;
        }
    }
    (!out.is_empty()).then_some(out)
}

fn parameter(lx: &[Token], receiver: &str) -> Option<usize> {
    if !matches!(
        word(lx, 0),
        Some("процедура" | "procedure" | "функция" | "function")
    ) || !sym(lx, 2, '(')
    {
        return None;
    }
    let end = lx.iter().position(|t| *t == Token::Sym(')'))?;
    if end < 3 || word(lx, end + 1).is_some_and(|w| EXPORT_WORDS.contains(&w)) {
        return None;
    }
    let index = lx[3..end]
        .split(|t| *t == Token::Sym(','))
        .position(|arg| {
            let n = usize::from(matches!(word(arg, 0), Some("знач" | "val")));
            arg.len() == n + 1 && word(arg, n) == Some(receiver)
        })?;
    let mut used = false;
    if has_directives(&lx[end + 1..]) {
        return None;
    }
    for i in end + 1..lx.len() {
        if word(lx, i).is_some_and(|w| EXECUTE_WORDS.contains(&w)) {
            return None;
        }
        if word(lx, i) == Some(receiver) && !sym(lx, i - 1, '.') {
            if !sym(lx, i + 1, '.') || word(lx, i + 2).is_none() || !sym(lx, i + 3, '(') {
                return None;
            }
            used = true;
        }
    }
    used.then_some(index)
}

pub(super) fn infer(
    conn: &rusqlite::Connection,
    path: &str,
    lx: &[Token],
    ctx: &Context<'_>,
    callees: &[String],
) -> Result<HashMap<String, String>> {
    let mut values = HashMap::new();
    let Some(target) = word(lx, 1) else {
        return Ok(values);
    };
    let receivers: HashSet<_> = callees
        .iter()
        .filter_map(|s| s.split_once('.').map(|(r, _)| name_key(r)))
        .collect();
    for receiver in receivers {
        let Some(pos) = parameter(lx, &receiver) else {
            continue;
        };
        let mut sites = conn.prepare_cached(
            "SELECT DISTINCT c.caller,c.callee FROM files f CROSS JOIN calls c ON c.file_id=f.id
             WHERE f.path=?1 AND instr(c.callee,'.')=0",
        )?;
        let mut rows = sites.query([path])?;
        let mut sources = HashSet::new();
        while let Some(row) = rows.next()? {
            if name_key(&row.get::<_, String>(1)?) == target {
                sources.insert(row.get::<_, String>(0)?);
            }
        }
        let mut body=conn.prepare_cached(
            "SELECT fn.body FROM files f CROSS JOIN functions fn ON fn.file_id=f.id WHERE f.path=?1 AND +fn.name=?2"
        )?;
        let mut module: Option<String> = None;
        let mut ok = true;
        for caller in sources {
            let mut rows = body.query(params![path, caller])?;
            let Some(row) = rows.next()? else {
                ok = false;
                break;
            };
            let tokens = lex(&row.get::<_, Option<String>>(0)?.unwrap_or_default());
            if rows.next()?.is_some() {
                ok = false;
                break;
            }
            let Some(indices) = actuals(&tokens, target, pos) else {
                ok = false;
                break;
            };
            let shadowed = shadowed_qualifiers(&tokens, ctx);
            let reads = flow::reads(&tokens, ctx, &shadowed, &indices.iter().copied().collect());
            for i in indices {
                let given = reads.get(&i).filter(|v| !v.unknown && v.modules.len() == 1);
                let Some(m) = given.and_then(|v| v.modules.values().next()) else {
                    ok = false;
                    break;
                };
                if m.contains('.') || module.as_ref().is_some_and(|v| name_key(v) != name_key(m)) {
                    ok = false;
                    break;
                }
                module = Some(m.clone());
            }
            if !ok {
                break;
            }
        }
        if let Some(m) = module.filter(|_| ok) {
            values.insert(receiver, m);
        }
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_proven_local_factories_are_accepted() {
        let factories = HashMap::from([(
            "common".into(),
            HashMap::from([("commonmodule".into(), false)]),
        )]);
        let ctx = Context {
            qualifiers: &factories,
            bare: &HashMap::new(),
            globals: &HashSet::new(),
            module_vars: &HashSet::new(),
            makers: &HashMap::new(),
            readonly: &HashMap::new(),
        };
        let wrapper = |lx: &[Token], ctx: &Context<'_>| wrapper(lx, ctx, &HashSet::new());
        let checked = r#"Функция ОбщийМодуль(Имя)
            Если Метаданные.ОбщиеМодули.Найти(Имя) <> Неопределено Тогда
                УстановитьБезопасныйРежим(Истина);
                Модуль = Вычислить(Имя);
            Иначе
                Модуль = Неопределено;
            КонецЕсли;
            Если ТипЗнч(Модуль) <> Тип("ОбщийМодуль") Тогда
                ВызватьИсключение "Ошибка";
            КонецЕсли;
            Возврат Модуль;
        КонецФункции"#;
        assert!(wrapper(&lex(checked), &ctx));
        // Проверки расставлены иначе, есть директивы компиляции и `#Если`.
        for other in [
            "Функция ОбщийМодуль(Имя)
                Модуль = Неопределено;
                Если Метаданные.ОбщиеМодули.Найти(Имя) <> Неопределено Тогда
                    Модуль = Вычислить(Имя);
                КонецЕсли;
                Возврат Модуль;
            КонецФункции",
            "&НаКлиентеНаСервереБезКонтекста
            Функция ОбщийМодуль(Имя)
            #Если Сервер Тогда
                Модуль = Вычислить(Имя);
            #Иначе
                Модуль = Вычислить(Имя);
                Если ТипЗнч(Модуль) <> Тип(\"ОбщийМодуль\") Тогда
                    ВызватьИсключение Имя;
                КонецЕсли;
            #КонецЕсли
                Возврат Модуль;
            КонецФункции",
            "Function CommonModule(Val Name) Return Eval(Name); EndFunction",
        ] {
            assert!(wrapper(&lex(other), &ctx), "{other}");
        }
        for wrong in [
            checked.replace("Вычислить(Имя)", "Вычислить(Другое)"),
            checked.replace("Возврат Модуль;", "Подменить(Модуль); Возврат Модуль;"),
            checked.replace("Возврат Модуль;", "Имя = \"Другой\"; Возврат Модуль;"),
            checked.replace("Возврат Модуль;", "Модуль = Другой(); Возврат Модуль;"),
        ] {
            assert!(!wrapper(&lex(&wrong), &ctx), "{wrong}");
        }
        for body in [
            "Return 42;",
            "Return Common.CommonModule(Other);",
            "Return Eval(Name).Other();",
            "Return Common.CommonModule(Name).Other();",
            "Return Unknown.CommonModule(Name);",
        ] {
            assert!(!wrapper(
                &lex(&format!("Function CommonModule(Name) {body} EndFunction")),
                &ctx
            ));
        }
    }

    #[test]
    fn unchanged_parameters_and_made_modules_are_proven() {
        for (body, kept) in [
            ("Функция Ф(М, Знач А, Б = \"1, 2\") Если ТипЗнч(М) = Тип(\"ОбщийМодуль\") Тогда А = 1; Б = 2; КонецЕсли; Возврат М;", vec![0, 1]),
            ("Процедура Ф(М) М = Другой;", vec![]),
            ("Процедура Ф(М) Подменить(М);", vec![]),
            ("Процедура Ф(М) Для Каждого М Из Список Цикл КонецЦикла;", vec![]),
            ("Процедура Ф(М, Знач А) Выполнить(Текст);", vec![1]),
            ("Процедура Ф() М.Открыть();", vec![]),
        ] {
            let mut got: Vec<_> = unchanged_parameters(&lex(body)).into_iter().collect();
            got.sort_unstable();
            assert_eq!(got, kept, "{body}");
        }
        let made = |body: &str| made_modules(&lex(body));
        assert_eq!(
            made("Функция Ф() Если А Тогда Возврат Вычислить(\"Первый\"); Иначе Возврат Вычислить(\"Второй\"); КонецЕсли; КонецФункции"),
            Some(vec!["Первый".to_owned(), "Второй".to_owned()])
        );
        for wrong in [
            "Функция Ф(А) Возврат Вычислить(\"Первый\"); КонецФункции",
            "Функция Ф() Возврат Вычислить(\"Первый.Поле\"); КонецФункции",
            "Функция Ф() Возврат Вычислить(\"Первый\").Поле; КонецФункции",
            "Функция Ф() Возврат Вычислить(\"Первый\"); Возврат А; КонецФункции",
            "Процедура Ф() А = 1; КонецПроцедуры",
        ] {
            assert_eq!(made(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn ambiguous_arguments_and_mutable_parameters_are_rejected() {
        for s in [
            "Handle();",
            "Handle(Other());",
            "Handle(M); Handle();",
            "Handle(M.Field);",
            "Obj.Handle(M);",
        ] {
            assert!(actuals(&lex(s), "handle", 0).is_none());
        }
        for s in [
            "Procedure Handle(M) Export M.Open();",
            "Procedure Handle(M) M = Other; M.Open();",
            "Procedure Handle(M) Change(M); M.Open();",
            "Procedure Handle(M=Undefined) M.Open();",
            "Procedure Handle(M) #If Client Then M.Open();",
        ] {
            assert!(parameter(&lex(s), "m").is_none());
        }
    }
}
