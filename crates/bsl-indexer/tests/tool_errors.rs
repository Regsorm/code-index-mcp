//! Ответы инструментов на неудачные вызовы: ошибка понятна и остаётся верным
//! JSON, данные доходят без искажений.
//!
//! `index` и `serve` запускаются настоящим бинарником дочерними процессами.
//! `CODE_INDEX_HOME` с поддельным демоном (он только отвечает `ready` на запрос
//! статуса пути) передаётся им одним.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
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
        start_fake_daemon(&ws.home());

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

fn start_fake_daemon(home: &Path) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(mut socket) = socket else { continue };
            let _ = socket.read(&mut [0u8; 4096]);
            let body = r#"{"status":"ready","path":"repo"}"#;
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let info = json!({
        "pid": std::process::id(),
        "version": "test",
        "http_host": "127.0.0.1",
        "http_port": port,
        "started_at": "2026-12-24T00:00:00Z"
    });
    std::fs::write(home.join("daemon.json"), info.to_string()).unwrap();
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
