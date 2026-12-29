//! Обработчики, имя которых код передаёт платформе строкой (#251):
//! `Новый ОписаниеОповещения("Имя", ЭтотОбъект)` и
//! `ПодключитьОбработчикОжидания("Имя", …)`.

use super::*;

/// Чья процедура названа.
#[derive(Debug, PartialEq, Clone)]
pub(crate) enum CallbackOwner {
    /// `ЭтотОбъект`.
    ThisObject,
    /// `ЭтаФорма`, а у обработчика ожидания — и отсутствие приёмника.
    ThisForm,
    /// Имя, возможно, общего модуля (ключ [`name_key`]).
    Named(String),
}

#[derive(Debug, PartialEq)]
pub(crate) struct Callback {
    /// Ключ имени процедуры.
    pub(crate) procedure: String,
    pub(crate) owner: CallbackOwner,
    /// Обработчик ожидания, а не описание оповещения.
    pub(crate) idle: bool,
    /// Строка от начала тела, первая — нулевая.
    pub(crate) line: usize,
}

const NOTIFY_WORDS: [&str; 3] = [
    "описаниеоповещения",
    "notifydescription",
    "callbackdescription",
];
const IDLE_WORDS: [&str; 2] = ["подключитьобработчикожидания", "attachidlehandler"];

fn owner(name: &str) -> CallbackOwner {
    match name {
        "этотобъект" | "thisobject" => CallbackOwner::ThisObject,
        "этаформа" | "thisform" => CallbackOwner::ThisForm,
        _ => CallbackOwner::Named(name.to_owned()),
    }
}

/// Обработчики, названные в теле процедуры строкой. Имя из переменной или
/// выражения не учитывается, модуль — тоже только простым именем.
pub(crate) fn callbacks(body: &str) -> Vec<Callback> {
    let (tokens, lines) = lex_lines(body);
    let lx = tokens.as_slice();
    let mut out = Vec::new();
    for i in 0..lx.len() {
        let Some(w) = word(lx, i).filter(|_| sym(lx, i + 1, '(')) else {
            continue;
        };
        if IDLE_WORDS.contains(&w) {
            let owner = if !sym(lx, i.wrapping_sub(1), '.') {
                Some(CallbackOwner::ThisForm)
            } else {
                // `Форма.ПодключитьОбработчикОжидания` — обработчик другой формы.
                word(lx, i.wrapping_sub(2))
                    .filter(|_| !sym(lx, i.wrapping_sub(3), '.'))
                    .map(owner)
                    .filter(|o| !matches!(o, CallbackOwner::Named(_)))
            };
            if let (Some(Token::Str(name)), Some(owner)) = (lx.get(i + 2), owner) {
                if sym(lx, i + 3, ',') || sym(lx, i + 3, ')') {
                    out.push(Callback {
                        procedure: name_key(name),
                        owner,
                        idle: true,
                        line: lines[i + 2],
                    });
                }
            }
        } else if NOTIFY_WORDS.contains(&w)
            && word(lx, i.wrapping_sub(1)).is_some_and(|p| NEW_WORDS.contains(&p))
        {
            // (Имя, Модуль, Параметры, ИмяОбработчикаОшибки, МодульОбработчикаОшибки)
            // Начало и длина каждого аргумента в лексемах.
            let mut arguments = vec![(i + 2, 0usize)];
            let mut depth = 0usize;
            for (j, token) in lx.iter().enumerate().skip(i + 2) {
                match token {
                    Token::Sym('(' | '[') => depth += 1,
                    Token::Sym(')') if depth == 0 => break,
                    Token::Sym(')' | ']') => depth = depth.saturating_sub(1),
                    Token::Sym(',') if depth == 0 => {
                        arguments.push((j + 1, 0));
                        continue;
                    }
                    _ => {}
                }
                if let Some(last) = arguments.last_mut() {
                    last.1 += 1;
                }
            }
            let single = |n: usize| match arguments.get(n) {
                Some(&(start, 1)) => Some(start),
                _ => None,
            };
            for (name, module) in [(0, 1), (3, 4)] {
                let (Some(name), Some(module)) = (single(name), single(module)) else {
                    continue;
                };
                if let (Token::Str(procedure), Some(module)) = (&lx[name], word(lx, module)) {
                    out.push(Callback {
                        procedure: name_key(procedure),
                        owner: owner(module),
                        idle: false,
                        line: lines[name],
                    });
                }
            }
        }
    }
    out
}

#[test]
fn callbacks_need_a_literal_name_and_a_plain_module() {
    let body = r#"Процедура Удалить(Команда)
        О = Новый ОписаниеОповещения("УдалитьЗавершение", ЭтотОбъект, Новый Структура("А, Б", 1, 2),
            "ПриОшибке", Клиент);
        О = New NotifyDescription("Done", ThisForm);
        ПодключитьОбработчикОжидания("Обновить", 1, Истина);
        ЭтотОбъект.ПодключитьОбработчикОжидания("Обновить2", 1);
        Форма.ПодключитьОбработчикОжидания("Чужой", 1);
        О = Новый ОписаниеОповещения(Имя, ЭтотОбъект);
        О = Новый ОписаниеОповещения("Склейка" + Имя, ЭтотОбъект);
        О = Новый ОписаниеОповещения("ПолеМодуля", Параметры.Модуль);
        // О = Новый ОписаниеОповещения("Комментарий", ЭтотОбъект);
    КонецПроцедуры"#;
    let found: Vec<_> = callbacks(body)
        .into_iter()
        .map(|c| (c.procedure, c.owner, c.idle, c.line))
        .collect();
    let entry = |name: &str, owner, idle, line| (name.to_owned(), owner, idle, line);
    assert_eq!(
        found,
        [
            entry("удалитьзавершение", CallbackOwner::ThisObject, false, 1),
            entry("приошибке", CallbackOwner::Named("клиент".into()), false, 2),
            entry("done", CallbackOwner::ThisForm, false, 3),
            entry("обновить", CallbackOwner::ThisForm, true, 4),
            entry("обновить2", CallbackOwner::ThisObject, true, 5),
        ]
    );
}
