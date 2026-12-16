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

fn local_call(lx: &[Token], open: usize) -> Option<&str> {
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

/// A private function can delegate directly to a known factory. The BSP
/// stand-alone processor instead guards Eval(name) with metadata and type
/// checks. Match its complete control flow, never just the function name.
fn wrapper(lx: &[Token], ctx: &Context<'_>) -> bool {
    if !matches!(word(lx, 0), Some("функция" | "function")) || !sym(lx, 2, '(') {
        return false;
    }
    let arg = if matches!(word(lx, 3), Some("знач" | "val")) {
        4
    } else {
        3
    };
    let Some(param) = word(lx, arg) else {
        return false;
    };
    if !sym(lx, arg + 1, ')') {
        return false;
    }
    let body = &lx[arg + 2..];
    if matches!(word(body, 0), Some("возврат" | "return")) {
        let (Some(q), Some(f)) = (word(body, 1), word(body, 3)) else {
            return false;
        };
        let end = 7 + usize::from(sym(body, 7, ';'));
        return q != param
            && !ctx.module_vars.contains(q)
            && !ctx.globals.contains(q)
            && ctx.qualifiers.get(q).is_some_and(|fs| fs.contains_key(f))
            && sym(body, 2, '.')
            && sym(body, 4, '(')
            && word(body, 5) == Some(param)
            && sym(body, 6, ')')
            && body.len() == end + 1
            && matches!(word(body, end), Some("конецфункции" | "endfunction"));
    }
    checked_eval(body, param, ctx)
}

fn checked_eval(b: &[Token], param: &str, ctx: &Context<'_>) -> bool {
    // Match pairs of Russian and English keywords, keeping the names of
    // the argument and the temporary variable consistent throughout.
    let mut i = 0;
    let mut take = |names: &str| {
        let ok = match b.get(i) {
            Some(Token::Word(w)) => names.split('|').any(|s| s == w),
            Some(Token::Sym(c)) => names.starts_with(*c) && names.chars().count() == 1,
            _ => false,
        };
        i += 1;
        ok
    };
    if ![
        "если|if",
        "метаданные|metadata",
        ".",
        "общиемодули|commonmodules",
        ".",
        "найти|find",
        "(",
        param,
        ")",
        "<",
        ">",
        "неопределено|undefined",
        "тогда|then",
        "установитьбезопасныйрежим|setsafemode",
        "(",
        "истина|true",
        ")",
        ";",
    ]
    .into_iter()
    .all(&mut take)
    {
        return false;
    }
    let Some(tmp) = word(b, 18) else {
        return false;
    };
    if tmp == param
        || ctx.module_vars.contains(tmp)
        || ctx.globals.contains(tmp)
        || ![
            tmp,
            "=",
            "вычислить|eval",
            "(",
            param,
            ")",
            ";",
            "иначе|else",
            tmp,
            "=",
            "неопределено|undefined",
            ";",
            "конецесли|endif",
            ";",
            "если|if",
            "типзнч|typeof",
            "(",
            tmp,
            ")",
            "<",
            ">",
            "тип|type",
            "(",
        ]
        .into_iter()
        .all(&mut take)
    {
        return false;
    }
    if !matches!(b.get(i),Some(Token::Str(s)) if FACTORY_KEYS.contains(&name_key(s).as_str())) {
        return false;
    }
    let tail = &b[i + 1..];
    if !sym(tail, 0, ')')
        || !matches!(word(tail, 1), Some("тогда" | "then"))
        || !matches!(word(tail, 2), Some("вызватьисключение" | "raise"))
    {
        return false;
    }
    let Some(end) = tail.iter().position(|t| *t == Token::Sym(';')) else {
        return false;
    };
    let rest = &tail[end + 1..];
    rest.len() == 6
        && matches!(word(rest, 0), Some("конецесли" | "endif"))
        && sym(rest, 1, ';')
        && matches!(word(rest, 2), Some("возврат" | "return"))
        && word(rest, 3) == Some(tmp)
        && sym(rest, 4, ';')
        && matches!(word(rest, 5), Some("конецфункции" | "endfunction"))
}

pub(super) fn add_wrappers(
    conn: &rusqlite::Connection,
    path: &str,
    ctx: &Context<'_>,
) -> Result<HashMap<String, bool>> {
    let mut stmt = conn.prepare_cached(
        "SELECT fn.name,fn.body FROM files f CROSS JOIN functions fn ON fn.file_id=f.id
         WHERE f.path=?1 AND (fn.name GLOB '[Оо][Бб]*[лЛ][ьЬ]' OR fn.name LIKE 'CommonModule')",
    )?;
    let mut rows = stmt.query([path])?;
    let mut found = HashMap::new();
    while let Some(row) = rows.next()? {
        let function = name_key(&row.get::<_, String>(0)?);
        if FACTORY_KEYS.contains(&function.as_str()) && !ctx.bare.contains_key(&function) {
            let source: Option<String> = row.get(1)?;
            let valid = source.is_some_and(|s| wrapper(&lex(&s), ctx));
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
    for i in end + 1..lx.len() {
        if sym(lx, i, '#') || word(lx, i).is_some_and(|w| EXECUTE_WORDS.contains(&w)) {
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
            let vars = module_variables(&tokens, ctx, &indices.iter().copied().collect(), &[]);
            for i in indices {
                let Some(m) = vars.get(word(&tokens, i).unwrap_or_default()) else {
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
        };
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
        assert!(!wrapper(
            &lex(&checked.replace("Вычислить(Имя)", "Вычислить(Другое)")),
            &ctx
        ));
        for body in [
            "Return 42;",
            "Return Common.CommonModule(Other);",
            "Return Eval(Name);",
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
