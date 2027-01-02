//! Ответы инструментов на неудачные вызовы: ошибка понятна и остаётся верным
//! JSON, данные доходят без искажений.
//!
//! `index` и `serve` запускаются настоящим бинарником дочерними процессами.
//! `CODE_INDEX_HOME` с поддельным демоном (он только отвечает `ready` на запрос
//! статуса пути) передаётся им одним.

mod fake_daemon;

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_bsl-indexer");

/// Временный каталог с `home` (для `CODE_INDEX_HOME`), папкой `py` на Python и
/// папкой `ut` на 1С. Обе проиндексированы.
struct Workspace {
    dir: PathBuf,
}

impl Workspace {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tool-errors-{name}-{}-{nanos}", std::process::id()));
        let ws = Self { dir };
        std::fs::create_dir_all(ws.home()).unwrap();
        fake_daemon::start(&ws.home());

        let long = "x".repeat(40_000);
        let long_and_end = format!("{long}\nend\n");
        let mut config = String::new();
        for (alias, language, files) in [
            (
                "py",
                "python",
                &[
                    ("a.py", "def f():\n    pass\n\n\ndef g():\n    f()\n"),
                    ("long.py", long.as_str()),
                    ("long.txt", long_and_end.as_str()),
                ][..],
            ),
            (
                "ut",
                "bsl",
                &[
                    ("Configuration.xml", "<MetaDataObject/>"),
                    ("Module.bsl", "Процедура А()\nКонецПроцедуры\n"),
                ],
            ),
        ] {
            let root = ws.dir.join(alias);
            std::fs::create_dir_all(&root).unwrap();
            for (file, text) in files {
                std::fs::write(root.join(file), text).unwrap();
            }
            config += &format!(
                "[[paths]]\npath = '{}'\nalias = '{alias}'\nlanguage = '{language}'\n",
                root.display()
            );
            let out = Command::new(BIN)
                .arg("index")
                .arg(&root)
                .env("CODE_INDEX_HOME", ws.home())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::fs::write(ws.home().join("daemon.toml"), config).unwrap();
        ws
    }

    fn home(&self) -> PathBuf {
        self.dir.join("home")
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Вызвать инструмент в новой сессии `serve` и вернуть текст ответа.
fn call(ws: &Workspace, tool: &str, args: Value) -> String {
    let home = ws.home();
    let mut child = Command::new(BIN)
        .arg("serve")
        .arg("--config")
        .arg(home.join("daemon.toml"))
        .env("CODE_INDEX_HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for message in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": tool, "arguments": args}}),
    ] {
        writeln!(stdin, "{message}").unwrap();
    }
    stdin.flush().unwrap();
    let response = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .find(|value| value["id"] == 2);
    let _ = child.kill();
    let _ = child.wait();
    let response = response.expect("serve закрыл вывод без ответа");
    response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{tool}: ответ без текста: {response}"))
        .to_string()
}

fn call_json(ws: &Workspace, tool: &str, args: Value) -> Value {
    let text = call(ws, tool, args);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{tool}: не JSON ({e}): {text}"))
}

/// Инструмент 1С на папке другого языка называет причину, а на своей работает.
#[test]
fn bsl_tool_names_the_language_of_a_foreign_repository() {
    let ws = Workspace::new("language");
    let args = |repo: &str| json!({"repo": repo, "full_name": "Catalog.A"});

    let foreign = call_json(&ws, "get_object_structure", args("py"));
    let error = foreign["error"].as_str().unwrap_or_default();
    assert!(error.contains("python"), "{foreign}");
    assert!(foreign.get("status").is_none(), "{foreign}");

    let own = call(&ws, "get_object_structure", args("ut"));
    assert!(!own.contains("работает только с репозиториями"), "{own}");
}

/// Неверное выражение и неверный образец пути: в тексте ошибки есть кавычка и
/// переводы строк, ответ остаётся верным JSON.
#[test]
fn invalid_patterns_are_reported_as_valid_json() {
    let ws = Workspace::new("json");
    let grep = call_json(&ws, "grep_body", json!({"repo": "py", "regex": "\"["}));
    let error = grep["error"].as_str().unwrap_or_default();
    assert!(error.contains("\"["), "{grep}");

    let search = call_json(
        &ws,
        "search_function",
        json!({"repo": "py", "query": "f", "path_glob": "\"["}),
    );
    let error = search["error"].as_str().unwrap_or_default();
    assert!(error.contains("path_glob"), "{search}");
}

/// Дробное число доходит до клиента до последнего знака.
#[test]
fn floats_are_not_changed_on_the_way_to_the_client() {
    let ws = Workspace::new("floats");
    let text = call(
        &ws,
        "bsl_sql",
        json!({"repo": "ut", "sql": "SELECT 92.69364161849711 AS x"}),
    );
    assert!(text.contains("92.69364161849711"), "{text}");
}

/// Пустой `repo` или `repos` рядом с заполненным не мешает вызову (#258), а два
/// заполненных селектора по-прежнему спорят.
#[test]
fn empty_repo_selectors_do_not_block_the_call() {
    let ws = Workspace::new("selectors");
    let ask = |selectors: Value| {
        let mut args = json!({"pattern": "def f"});
        for (key, value) in selectors.as_object().unwrap() {
            args[key] = value.clone();
        }
        call_json(&ws, "grep_code", args)
    };
    let one = ask(json!({"repo": "py"}));
    assert!(one["result"]["files"]["a.py"].is_array(), "{one}");
    for selectors in [
        json!({"repo": "py", "repos": null}),
        json!({"repo": "py", "repos": []}),
    ] {
        let answer = ask(selectors.clone());
        assert_eq!(
            answer["result"]["files"], one["result"]["files"],
            "{selectors}"
        );
        assert!(answer.get("unknown_params").is_none(), "{answer}");
    }
    let set = |answer: &Value| answer["result"]["repos"][0]["payload"]["result"]["files"].clone();
    let many = ask(json!({"repos": ["py"]}));
    assert!(set(&many)["a.py"].is_array(), "{many}");
    for selectors in [
        json!({"repo": null, "repos": ["py"]}),
        json!({"repo": "", "repos": ["py"]}),
    ] {
        assert_eq!(set(&ask(selectors.clone())), set(&many), "{selectors}");
    }
    // Инструмент одного репозитория тоже не спотыкается о пустой repos.
    let body = call_json(
        &ws,
        "get_function",
        json!({"repo": "py", "name": "f", "repos": null}),
    );
    assert_eq!(body["result"][0]["name"], "f", "{body}");
}

/// Все вызовы подряд в одной сессии `serve`, ответы в том же порядке.
fn session(ws: &Workspace, calls: &[(&str, Value)]) -> Vec<Value> {
    let home = ws.home();
    let mut child = Command::new(BIN)
        .arg("serve")
        .arg("--config")
        .arg(home.join("daemon.toml"))
        .env("CODE_INDEX_HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut ask = |id: usize, method: &str, params: Value| -> Value {
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
        lines
            .by_ref()
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
            .find(|value| value["id"] == id)
            .unwrap_or_else(|| panic!("serve закрыл вывод: {message}"))
    };
    ask(
        0,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}),
    );
    let answers = calls
        .iter()
        .enumerate()
        .map(|(i, (tool, args))| {
            if *tool == "tools/list" {
                return ask(i + 1, "tools/list", json!({}))["result"]["tools"].clone();
            }
            let answer = ask(
                i + 1,
                "tools/call",
                json!({"name": tool, "arguments": args}),
            );
            let text = answer["result"]["content"][0]["text"].as_str();
            text.and_then(|text| serde_json::from_str(text).ok())
                .unwrap_or(answer)
        })
        .collect();
    let _ = child.kill();
    let _ = child.wait();
    answers
}

/// Каждый параметр каждого инструмента: чужой тип, нулевой знак и пустое обязательное
/// значение дают отказ, который называет параметр. Перечень берётся из `tools/list`, и
/// новый инструмент проверяется сам (#267).
#[test]
fn every_parameter_of_every_tool_refuses_a_wrong_value() {
    let ws = Workspace::new("every");
    let tools = session(&ws, &[("tools/list", json!({}))]).remove(0);
    let mut calls: Vec<(&str, Value)> = Vec::new();
    let mut names: Vec<&str> = Vec::new();
    for tool in tools.as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let schema = &tool["inputSchema"];
        for (param, spec) in schema["properties"].as_object().into_iter().flatten() {
            if param == "repo" || param == "repos" {
                continue;
            }
            let kind = spec["type"].to_string();
            let mut wrong = vec![json!({"a": 1})];
            if kind.contains("string") {
                wrong.extend([json!(5), json!(true), json!(["x"]), json!("а\u{0}б")]);
            } else if kind.contains("array") {
                wrong.extend([json!("x"), json!(5)]);
                if spec["items"]["type"] == "string" {
                    wrong.extend([json!([5]), json!([null]), json!([{"a": 1}]), json!([["x"]])]);
                }
            } else {
                wrong.extend([json!("net"), json!(1.5), json!([1])]);
            }
            let required = schema["required"].as_array().into_iter().flatten();
            if required.clone().any(|name| name == param) {
                wrong.extend([json!(""), json!("  "), json!([]), json!({}), json!(null)]);
            }
            for value in wrong {
                let repo = if name == "get_object_structure" {
                    "ut"
                } else {
                    "py"
                };
                calls.push((name, json!({"repo": repo, param: value})));
                names.push(param);
            }
        }
    }
    assert!(calls.len() > 500, "{}", calls.len());
    let silent: Vec<String> = session(&ws, &calls)
        .into_iter()
        .zip(calls.iter().zip(&names))
        .filter(|(answer, (_, param))| {
            let error = answer["error"].as_str().unwrap_or_default();
            let listed = answer["invalid_params"].as_array();
            !error.contains(**param)
                || !listed.is_some_and(|items| items.iter().any(|item| item["param"] == ***param))
        })
        .map(|(answer, ((tool, args), _))| format!("{tool} {args} -> {answer}"))
        .collect();
    assert!(silent.is_empty(), "{}", silent.join("\n"));
}

/// Пустые необязательные параметры не меняют ответ, но названы в нём (#267).
#[test]
fn blank_optional_parameters_do_not_change_the_answer() {
    let ws = Workspace::new("blank");
    let plain = [
        ("find_symbol", json!({"repo": "py", "name": "f"})),
        ("get_function", json!({"repo": "py", "name": "f"})),
        ("get_callers", json!({"repo": "py", "function_name": "f"})),
        ("grep_code", json!({"repo": "py", "pattern": "def f"})),
        ("search_function", json!({"repo": "py", "query": "f"})),
        ("list_files", json!({"repo": "py"})),
    ];
    let blank = plain.clone().map(|(tool, mut args)| {
        for key in ["language", "path_glob"] {
            args[key] = json!("");
        }
        (tool, args)
    });
    let mut answers = session(&ws, &[plain.clone().to_vec(), blank.to_vec()].concat());
    let blank = answers.split_off(plain.len());
    for (((tool, _), plain), blank) in plain.iter().zip(answers).zip(blank) {
        assert!(!plain["result"].is_null(), "{tool}: {plain}");
        assert_eq!(plain["result"], blank["result"], "{tool}");
        assert_eq!(
            blank["empty_params_ignored"],
            json!(["language", "path_glob"]),
            "{tool}: {blank}"
        );
    }
}

/// Пустой ответ называет настоящую причину: неверную маску пути, а не имя, которое есть;
/// перебитый параметр; пустой набор, а не конец страниц (#267).
#[test]
fn an_empty_answer_names_the_real_cause() {
    let ws = Workspace::new("cause");
    let hint = |answer: &Value| answer["hint"].as_str().unwrap_or_default().to_string();
    for (tool, key) in [
        ("find_symbol", "name"),
        ("get_function", "name"),
        ("search_function", "query"),
    ] {
        let answer = call_json(
            &ws,
            tool,
            json!({"repo": "py", key: "f", "path_glob": "no/**"}),
        );
        assert!(hint(&answer).contains("path_glob"), "{tool}: {answer}");
        let answer = call_json(&ws, tool, json!({"repo": "py", key: "zzz"}));
        assert!(!hint(&answer).contains("path_glob"), "{tool}: {answer}");
    }
    // Маска верна, имени под ней нет: назван и отбор.
    let answer = call_json(
        &ws,
        "find_symbol",
        json!({"repo": "py", "name": "f", "path_glob": "long.py"}),
    );
    assert!(hint(&answer).contains("без него"), "{answer}");

    let answer = call_json(
        &ws,
        "find_symbol",
        json!({"repo": "py", "name": "f", "path_glob": "a.py", "path": "b.py"}),
    );
    assert!(answer["params_not_applied"]["path"].is_string(), "{answer}");

    let answer = call_json(
        &ws,
        "find_symbol",
        json!({"repo": "py", "name": "zzz", "offset": 1}),
    );
    assert!(!hint(&answer).contains("предыдущая страница"), "{answer}");
    let answer = call_json(
        &ws,
        "find_symbol",
        json!({"repo": "py", "name": "f", "offset": 9}),
    );
    assert!(hint(&answer).contains("предыдущая страница"), "{answer}");

    let node = |path: &str, name: &str| {
        let args = json!({"repo": "ut", "path": path, "name": name});
        call_json(&ws, "get_node_structure", args)["error"].to_string()
    };
    assert!(node("Нет/Module.bsl", "А").contains("модуль «Нет/Module.bsl»"));
    assert!(node("Module.bsl", "Б").contains("процедура «Б»"));
}

/// Отрицательное число - ошибка и у инструмента ядра, и у инструмента 1С, а не
/// ответ с молча подставленным значением.
#[test]
fn negative_numbers_are_refused() {
    let ws = Workspace::new("negative");
    for (tool, param, args) in [
        (
            "get_call_tree",
            "depth",
            json!({"repo": "py", "root": "g", "depth": -5}),
        ),
        (
            "get_imports",
            "file_id",
            json!({"repo": "py", "file_id": -5}),
        ),
        (
            "get_object_structure",
            "max_response_bytes",
            json!({"repo": "ut", "full_name": "Catalog.X", "max_response_bytes": -5}),
        ),
    ] {
        let answer = call_json(&ws, tool, args);
        let error = answer["error"].as_str().unwrap_or_default();
        assert!(
            error.contains(param) && error.contains("отрицательным"),
            "{tool}: {answer}"
        );
    }
}

/// #232: `path` принимается как у соседних инструментов, а файл, которого нет, назван
/// в ошибке — пустой ответ читался бы как «импортов нет».
#[test]
fn imports_of_a_missing_file_are_refused() {
    let ws = Workspace::new("imports");
    let known = call_json(&ws, "get_imports", json!({"repo": "py", "path": "a.py"}));
    assert_eq!(known["result"], json!([]), "{known}");
    assert!(known.get("unknown_params").is_none(), "{known}");
    let missing = call_json(&ws, "get_imports", json!({"repo": "py", "path": "b.py"}));
    assert!(
        missing["error"].as_str().unwrap().contains("b.py"),
        "{missing}"
    );
}

/// Отказ называет причину, а пустой построчный поиск — шаблон, которому нужны две строки.
#[test]
fn grep_explains_the_pattern() {
    let ws = Workspace::new("pattern");
    for tool in ["grep_code", "grep_text", "grep_body"] {
        let answer = call_json(&ws, tool, json!({"repo": "py", "regex": "f("}));
        let error = answer["error"].as_str().unwrap_or_default();
        assert!(error.contains("unclosed group"), "{tool}: {answer}");
    }
    for tool in ["grep_code", "grep_text"] {
        for (regex, two_lines) in [(r"pass\n+def", true), (r"absent[^\n]", false)] {
            let answer = call_json(&ws, tool, json!({"repo": "py", "regex": regex}));
            let hint = answer["hint"].as_str().unwrap_or_default();
            assert!(hint.contains("0 совпадений"), "{tool}: {answer}");
            let explained = hint.contains("каждой строкой отдельно");
            assert_eq!(explained, two_lines, "{tool}: {answer}");
        }
    }
}

/// Строка длиннее предела ответа названа, а продолжение не ведёт за конец файла.
#[test]
fn a_cut_line_is_named() {
    let ws = Workspace::new("long");
    let read = |file: &str, range: Value| {
        let mut args = json!({"repo": "py", "path": file});
        args.as_object_mut()
            .unwrap()
            .extend(range.as_object().unwrap().clone());
        call_json(&ws, "read_file", args)
    };
    for (file, next) in [("long.py", Value::Null), ("long.txt", json!(2))] {
        let answer = read(file, json!({}));
        let hint = answer["result"]["hint"].as_str().unwrap_or_default();
        assert!(
            hint.contains("показано её начало, 32768 байт из 40000"),
            "{hint}"
        );
        assert!(hint.contains("line_start=1"), "{hint}");
        assert_eq!(answer["page"]["next_line"], next, "{file}");
        let whole = read(file, json!({"line_start": 1, "line_end": 1}));
        assert_eq!(
            whole["result"]["content"].as_str().unwrap().len(),
            40_000,
            "{file}"
        );
        assert!(whole["result"].get("hint").is_none(), "{file}");
    }
}
