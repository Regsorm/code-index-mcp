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

        let mut config = String::new();
        for (alias, language, files) in [
            (
                "py",
                "python",
                &[("a.py", "def f():\n    pass\n\n\ndef g():\n    f()\n")][..],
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

/// Выполнить запрос MCP в новой сессии `serve` и вернуть ответ целиком.
fn request(ws: &Workspace, method: &str, params: Value) -> Value {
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
        json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params}),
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
    response.expect("serve закрыл вывод без ответа")
}

/// Вызвать инструмент в новой сессии `serve` и вернуть текст ответа.
fn call(ws: &Workspace, tool: &str, args: Value) -> String {
    let response = request(ws, "tools/call", json!({"name": tool, "arguments": args}));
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

impl Workspace {
    /// Та же папка с профилем `compact` и дополнительными строками `[tools]`.
    fn compact(name: &str, tools: &str) -> Self {
        let ws = Self::new(name);
        let path = ws.home().join("daemon.toml");
        let config = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            format!("{config}[tools]\nprofile = \"compact\"\n{tools}"),
        )
        .unwrap();
        ws
    }
}

/// #230: в профиле `compact` список инструментов короткий, а `run` отвечает так же,
/// как прямой вызов.
#[test]
fn compact_profile_runs_the_same_operations() {
    let full = Workspace::new("compact-full");
    let ws = Workspace::compact("compact", "");
    let list = |ws: &Workspace| request(ws, "tools/list", json!({}))["result"]["tools"].take();
    let tools = list(&ws);
    let names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["catalog", "help", "run"]);
    let text = tools.to_string();
    assert!(!text.contains("full_name") && !text.contains("path_glob"));

    let published = list(&full);
    assert!(text.len() * 10 < published.to_string().len());
    let catalog = call_json(&ws, "catalog", json!({}));
    // Git-слой в этих папках выключен: операций git в каталоге нет.
    let names = |tools: &Value| -> std::collections::BTreeSet<String> {
        let names = tools.as_array().unwrap().iter();
        names
            .map(|t| t["name"].as_str().unwrap().to_string())
            .filter(|name| !name.starts_with("git_"))
            .collect()
    };
    let rows = &catalog["result"]["tools"];
    assert_eq!(names(rows), names(&published));
    assert_eq!(names(rows).len(), rows.as_array().unwrap().len());

    for (tool, args) in [
        ("get_function", json!({"repo": "py", "name": "f"})),
        // Синоним параметра и ключ, которого у инструмента нет.
        (
            "get_callers",
            json!({"repo": "py", "name": "f", "чужой": 1}),
        ),
        ("grep_code", json!({"repos": ["py", "ut"], "regex": "f|А"})),
        ("bsl_sql", json!({"repo": "ut", "sql": "SELECT 1 AS x"})),
    ] {
        let run = call(&ws, "run", json!({"tool": tool, "args": args}));
        assert_eq!(run, call(&ws, tool, args), "{tool}");
    }
}

/// #230: отказ `run` называет операцию и поле.
#[test]
fn compact_profile_names_the_operation_and_the_argument() {
    let ws = Workspace::compact(
        "compact-errors",
        "enabled = [\"get_function\", \"get_callers\", \"grep_code\", \"get_data_links\", \"get_node_structure\"]\n",
    );
    for (tool, args, field) in [
        // Ядро: разбор serde поля не называет.
        (
            "get_callers",
            json!({"repo": "py", "function_name": "f", "limit": "5"}),
            "limit",
        ),
        ("get_callers", json!({"repo": "py"}), "function_name"),
        ("get_callers", json!({"function_name": "f"}), "repo"),
        // Поиск по набору репозиториев.
        (
            "grep_code",
            json!({"repo": "py", "regex": "f", "limit": "5"}),
            "limit",
        ),
        (
            "grep_code",
            json!({"repo": "py", "regex": "f", "path_glob": "["}),
            "path_glob",
        ),
        (
            "grep_code",
            json!({"repos": ["py", "ut"], "regex": "f", "limit": "5"}),
            "limit",
        ),
        // Неизвестный репозиторий.
        ("get_function", json!({"repo": "zz", "name": "f"}), "repo"),
        (
            "grep_code",
            json!({"repo": "zz", "regex": "f"}),
            "алиас 'zz'",
        ),
        (
            "get_data_links",
            json!({"repo": "zz", "object": "Catalog.A"}),
            "repo",
        ),
        // Расширение 1С.
        (
            "get_data_links",
            json!({"repo": "ut", "object": "Catalog.A", "limit": "5"}),
            "limit",
        ),
        ("get_data_links", json!({"repo": "ut"}), "object"),
        ("get_node_structure", json!({"repo": "ut"}), "name"),
        (
            "read_file",
            json!({"repo": "py", "path": "a.py"}),
            "[tools].enabled",
        ),
        ("нет", json!({}), "catalog"),
        ("run", json!({"tool": "get_function"}), "catalog"),
    ] {
        let response = request(
            &ws,
            "tools/call",
            json!({"name": "run", "arguments": {"tool": tool, "args": args}}),
        );
        let text = match response.get("error") {
            Some(error) => error["message"].as_str().unwrap().to_string(),
            None => response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string(),
        };
        assert!(
            text.contains(tool) && text.contains(field),
            "{tool}: {response}"
        );
        assert!(
            response.get("error").is_some()
                || response["result"]["isError"] == true
                || text.contains("\"error\"")
                || text.contains("unknown_repo"),
            "{tool}: {response}"
        );
    }
}
