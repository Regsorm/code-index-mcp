//! Страницы ответа через настоящий сервер: готовый вызов `page.next_call`
//! исполняется буквально, пока `has_more` не станет ложным, и склейка страниц
//! обязана совпасть с полным списком — без повторов, пропусков и с тем же порядком.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Map, Value};

const BIN: &str = env!("CARGO_BIN_EXE_bsl-indexer");

struct Server {
    dir: PathBuf,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    id: u64,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn write(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Двадцать три файла с одинаковым содержимым: релевантность у всех равна, и порядок
/// держится только на последнем ключе сортировки.
fn python_files(root: &Path) {
    for i in 0..23 {
        let dir = if i % 3 == 0 { "it's" } else { "src" };
        let import = "import json\n".repeat(1 + i % 2);
        write(
            root,
            &format!("{dir}/m{i:02}.py"),
            &format!("{import}def shared(a):\n    target()\n    return 'needle'\n\n\nclass Same:\n    pass\n\n\ndef only_{i:02}():\n    shared(1)\n"),
        );
        write(
            root,
            &format!("{dir}/n{i:02}.md"),
            "needle in text\nneedle again\n",
        );
    }
    write(
        root,
        "src/hub.py",
        &format!(
            "def target():\n    pass\n\n\ndef hub():\n{}",
            (0..23)
                .map(|i| format!("    only_{i:02}()\n"))
                .collect::<String>()
        ),
    );
}

fn object(kind: &str, name: &str, children: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\" \
         xmlns:cfg=\"http://v8.1c.ru/8.1/data/enterprise/current-config\" xmlns:v8=\"http://v8.1c.ru/8.1/data/core\">\
         <{kind} uuid=\"00000000-0000-4000-8000-{:012x}\"><Properties><Name>{name}</Name></Properties>\
         <ChildObjects>{children}</ChildObjects></{kind}></MetaDataObject>",
        name.bytes().fold(7u64, |a, b| (a * 31 + u64::from(b)) % 0xffff_ffff)
    )
}

fn bsl_files(root: &Path) {
    let names: Vec<String> = (0..60).map(|i| format!("Модуль{i:02}")).collect();
    let mut listed: String = names
        .iter()
        .map(|n| format!("<CommonModule>{n}</CommonModule>"))
        .collect();
    listed += "<Catalog>Товары</Catalog>";
    let attribute = |i: usize| {
        format!("<Attribute uuid=\"00000000-0000-4000-9000-{i:012x}\"><Properties><Name>Реквизит{i}</Name><Type><v8:Type>cfg:CatalogRef.Товары</v8:Type></Type></Properties></Attribute>")
    };
    for i in 0..23 {
        listed += &format!("<Document>Заказ{i:02}</Document>");
        write(
            root,
            &format!("Documents/Заказ{i:02}.xml"),
            &object("Document", &format!("Заказ{i:02}"), &attribute(i)),
        );
    }
    write(
        root,
        "Configuration.xml",
        &object("Configuration", "Конф", &listed),
    );
    let forms: String = (0..5).map(|i| format!("<Form>Форма{i}</Form>")).collect();
    write(
        root,
        "Catalogs/Товары.xml",
        &object("Catalog", "Товары", &forms),
    );
    for i in 0..5 {
        write(
            root,
            &format!("Catalogs/Товары/Forms/Форма{i}.xml"),
            &object("Form", &format!("Форма{i}"), ""),
        );
        write(root, &format!("Catalogs/Товары/Forms/Форма{i}/Ext/Form.xml"), "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Form xmlns=\"http://v8.1c.ru/8.3/xcf/logform\"><Events><Event name=\"OnOpen\">ПриОткрытии</Event><Event name=\"OnClose\">ПриЗакрытии</Event></Events></Form>");
    }
    for name in &names {
        write(
            root,
            &format!("CommonModules/{name}.xml"),
            &object("CommonModule", name, ""),
        );
        write(
            root,
            &format!("CommonModules/{name}/Ext/Module.bsl"),
            "// Расчёт скидки\nПроцедура РассчитатьСкидку() Экспорт\n\tДля Сч = 1 По 3 Цикл\n\t\tПроверить();\n\tКонецЦикла;\n\tЕсли Истина Тогда\n\t\tПроверить();\n\tКонецЕсли;\nКонецПроцедуры\n\nПроцедура Проверить()\nКонецПроцедуры\n",
        );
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
            let _ = write!(socket, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        }
    });
    let info = json!({"pid": std::process::id(), "version": "test", "http_host": "127.0.0.1", "http_port": port, "started_at": "2026-12-26T00:00:00Z"});
    std::fs::write(home.join("daemon.json"), info.to_string()).unwrap();
}

impl Server {
    fn start(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pages-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        start_fake_daemon(&home);
        python_files(&dir.join("py"));
        bsl_files(&dir.join("ut"));
        let mut config = String::new();
        for (alias, language) in [("py", "python"), ("ut", "bsl")] {
            let root = dir.join(alias);
            config += &format!(
                "[[paths]]\npath = '{}'\nalias = '{alias}'\nlanguage = '{language}'\n",
                root.display()
            );
            let out = Command::new(BIN)
                .arg("index")
                .arg(&root)
                .env("CODE_INDEX_HOME", &home)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::fs::write(home.join("daemon.toml"), config).unwrap();
        let mut child = Command::new(BIN)
            .args(["serve", "--config"])
            .arg(home.join("daemon.toml"))
            .env("CODE_INDEX_HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (stdin, stdout) = (
            child.stdin.take().unwrap(),
            BufReader::new(child.stdout.take().unwrap()),
        );
        let mut server = Self {
            dir,
            child,
            stdin,
            stdout,
            id: 0,
        };
        server.request("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}));
        writeln!(
            server.stdin,
            "{}",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        .unwrap();
        server
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params})
        )
        .unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "сервер закрылся"
            );
            let answer: Value = serde_json::from_str(&line).unwrap();
            if answer["id"] == self.id {
                return answer;
            }
        }
    }

    fn call(&mut self, tool: &str, args: &Map<String, Value>) -> Value {
        let answer = self.request("tools/call", json!({"name": tool, "arguments": args}));
        let Some(text) = answer["result"]["content"][0]["text"].as_str() else {
            return json!({"error": answer["error"]["message"]});
        };
        serde_json::from_str(text).unwrap_or_else(|_| json!({"error": text}))
    }
}

/// Разобрать `tool(key='v', n=1)` так, как это сделает читатель подсказки.
fn parse_call(call: &str) -> (String, Map<String, Value>) {
    let (tool, rest) = call.split_once('(').unwrap();
    let mut rest = rest.strip_suffix(')').unwrap();
    let mut args = Map::new();
    while !rest.is_empty() {
        let (key, tail) = rest.split_once('=').unwrap();
        let (value, used) = if let Some(quoted) = tail.strip_prefix('\'') {
            let end = quoted.find('\'').unwrap();
            (json!(quoted[..end]), end + 2)
        } else if tail.starts_with('"') && !tail.contains('\\') {
            let end = tail[1..].find('"').unwrap();
            (json!(tail[1..=end]), end + 2)
        } else {
            let mut stream = serde_json::Deserializer::from_str(tail).into_iter::<Value>();
            let value = stream.next().unwrap().unwrap();
            (value, stream.byte_offset())
        };
        args.insert(key.to_string(), value);
        rest = tail[used..].strip_prefix(", ").unwrap_or("");
    }
    (tool.to_string(), args)
}

fn page_of(answer: &Value) -> Value {
    [&answer["page"], &answer["result"]["page"]]
        .into_iter()
        .find(|p| p.is_object())
        .cloned()
        .unwrap_or(Value::Null)
}

/// Строки ответа в одном виде для всех форм: списки, словари «файл → строки».
fn rows_of(answer: &Value, key: &str) -> Vec<String> {
    let place = [&answer[key], &answer["result"][key]]
        .into_iter()
        .find(|v| !v.is_null())
        .cloned()
        .unwrap_or(Value::Null);
    match &place {
        Value::Array(rows) => rows.iter().map(Value::to_string).collect(),
        Value::Object(files) => files
            .iter()
            .flat_map(|(file, rows)| {
                rows.as_array()
                    .into_iter()
                    .flatten()
                    .map(move |row| format!("{file}|{row}"))
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Пройти все страницы по `next_call`, начиная с `args`.
fn walk(
    server: &mut Server,
    tool: &str,
    args: &Map<String, Value>,
    key: &str,
) -> (Vec<String>, usize) {
    let (mut rows, mut args, mut pages) = (Vec::new(), args.clone(), 0);
    loop {
        let answer = server.call(tool, &args);
        assert!(answer.get("error").is_none(), "{tool} {args:?}: {answer}");
        assert!(
            answer.get("unknown_params").is_none(),
            "{tool} {args:?}: {answer}"
        );
        rows.extend(rows_of(&answer, key));
        pages += 1;
        assert!(pages < 400, "{tool}: страницы не кончаются");
        let page = page_of(&answer);
        if page["has_more"] != true {
            assert!(page["next_call"].is_null(), "{tool}: {page}");
            return (rows, pages);
        }
        let (next_tool, next) = parse_call(
            page["next_call"]
                .as_str()
                .unwrap_or_else(|| panic!("{tool}: {page}")),
        );
        assert_eq!(next_tool, tool);
        assert_ne!(next, args, "{tool}: продолжение стоит на месте");
        args = next;
    }
}

fn args(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

/// (инструмент, аргументы, список в ответе, сколько строк должно быть).
fn listed_cases() -> Vec<(&'static str, Value, &'static str, usize)> {
    vec![
        (
            "search_function",
            json!({"repo": "py", "query": "shared"}),
            "result",
            46,
        ),
        (
            "search_function",
            json!({"repo": "py", "query": "shared", "path_glob": "it's/**"}),
            "result",
            16,
        ),
        (
            "search_function",
            json!({"repo": "py", "query": "shared", "language": "python"}),
            "result",
            46,
        ),
        (
            "search_class",
            json!({"repo": "py", "query": "Same"}),
            "result",
            23,
        ),
        (
            "search_class",
            json!({"repo": "py", "query": "Same", "path_glob": "src/**"}),
            "result",
            15,
        ),
        (
            "search_text",
            json!({"repo": "py", "query": "needle"}),
            "result",
            23,
        ),
        (
            "search_text",
            json!({"repo": "py", "query": "needle", "path_glob": "it's/**"}),
            "result",
            8,
        ),
        (
            "grep_text",
            json!({"repo": "py", "regex": "needle"}),
            "files",
            46,
        ),
        (
            "grep_text",
            json!({"repo": "py", "regex": "ne+dle\\b", "path_glob": "it's/**", "context_lines": 1}),
            "files",
            16,
        ),
        (
            "grep_code",
            json!({"repo": "py", "regex": "shared"}),
            "files",
            46,
        ),
        (
            "grep_body",
            json!({"repo": "py", "pattern": "shared"}),
            "files",
            46,
        ),
        (
            "grep_body",
            json!({"repo": "py", "regex": "target", "path_glob": "src/**"}),
            "files",
            16,
        ),
        (
            "get_callers",
            json!({"repo": "py", "function_name": "shared"}),
            "result",
            23,
        ),
        (
            "get_callees",
            json!({"repo": "py", "function_name": "hub"}),
            "result",
            23,
        ),
        (
            "get_imports",
            json!({"repo": "py", "module": "json"}),
            "result",
            34,
        ),
        (
            "list_files",
            json!({"repo": "py", "pattern": "**/*.md"}),
            "result",
            23,
        ),
        (
            "search_terms",
            json!({"repo": "ut", "query": "рассчитать скидку"}),
            "results",
            60,
        ),
        (
            "bsl_sql",
            json!({"repo": "ut", "sql": "SELECT full_name FROM metadata_objects ORDER BY full_name"}),
            "rows",
            84,
        ),
        (
            "query_call_sites",
            json!({"repo": "ut", "callee": "Проверить"}),
            "calls",
            120,
        ),
        (
            "get_data_links",
            json!({"repo": "ut", "object": "Catalog.Товары", "direction": "in"}),
            "in",
            23,
        ),
    ]
}

#[test]
fn pages_join_into_the_whole_list() {
    let mut server = Server::start("join");
    for (tool, base, key, count) in listed_cases() {
        let mut whole = args(base.clone());
        whole.insert("limit".into(), json!(200));
        let (reference, _) = walk(&mut server, tool, &whole, key);
        assert_eq!(reference.len(), count, "{tool} {base}: {reference:?}");
        let unique: std::collections::HashSet<_> = reference.iter().collect();
        // Одинаковыми бывают только строки, различимые лишь в индексе (импорты).
        if tool != "get_imports" {
            assert_eq!(unique.len(), count, "{tool} {base}: повторы");
        }
        for limit in [1, 2, 7, 23] {
            let mut paged = args(base.clone());
            paged.insert("limit".into(), json!(limit));
            let (mut rows, pages) = walk(&mut server, tool, &paged, key);
            // Соседние совпадения на разных страницах несут общий контекст: строка
            // повторяется, но не теряется и порядка не меняет.
            if base.get("context_lines").is_some() {
                let mut seen = std::collections::HashSet::new();
                rows.retain(|row| seen.insert(row.clone()));
            }
            assert_eq!(rows, reference, "{tool} {base}, страница {limit}");
            assert!(pages >= count.div_ceil(limit), "{tool}: страниц {pages}");
        }
        // Без offset и limit — прежний первый ответ: начало того же списка.
        let first = rows_of(&server.call(tool, &args(base.clone())), key);
        assert_eq!(first, reference[..first.len()], "{tool} {base}: умолчание");
        // Нулевое смещение ничего не меняет, за концом — пустая последняя страница.
        let mut zero = args(base.clone());
        zero.insert("offset".into(), json!(0));
        assert_eq!(
            rows_of(&server.call(tool, &zero), key),
            first,
            "{tool}: offset 0"
        );
        zero.insert("offset".into(), json!(100_000));
        assert!(walk(&mut server, tool, &zero, key).0.is_empty(), "{tool}");
        // Любое смещение — ровно хвост списка.
        for offset in [1, count / 2, count - 1, count] {
            zero.insert("offset".into(), json!(offset));
            let (tail, _) = walk(&mut server, tool, &zero, key);
            if base.get("context_lines").is_none() {
                assert_eq!(tail, reference[offset..], "{tool} {base}, offset {offset}");
            }
        }
        zero.insert("offset".into(), json!(-1));
        assert!(
            server.call(tool, &zero)["error"]
                .to_string()
                .contains("offset"),
            "{tool}"
        );
    }
}

/// Инструменты без `limit`: страницы задаёт предел списка или размер ответа.
#[test]
fn folded_answers_open_page_by_page() {
    let mut server = Server::start("folded");
    let symbol = args(json!({"repo": "ut", "name": "РассчитатьСкидку"}));
    assert_eq!(
        walk(&mut server, "get_function", &symbol, "result").0.len(),
        60
    );
    assert_eq!(
        walk(&mut server, "find_symbol", &symbol, "functions")
            .0
            .len(),
        60
    );
    // Определений мало — тела отдаются сразу, и со смещением тоже.
    let few = args(json!({"repo": "py", "name": "shared", "path_glob": "src/m0[12].py"}));
    let bodies = rows_of(&server.call("get_function", &few), "result");
    assert!(
        bodies.len() == 2 && bodies.iter().all(|row| row.contains("needle")),
        "{bodies:?}"
    );
    let mut second = few.clone();
    second.insert("offset".into(), json!(1));
    let rest = rows_of(&server.call("get_function", &second), "result");
    assert_eq!(rest, bodies[1..]);
    // Ответ больше предела размера: срезанные строки приходят следующей страницей.
    let wide = args(
        json!({"repo": "ut", "limit": 5000, "sql": "SELECT m.full_name, n.full_name, 'Длинное пояснение к паре объектов' FROM metadata_objects m, metadata_objects n ORDER BY 1, 2 LIMIT 1500"}),
    );
    let (rows, pages) = walk(&mut server, "bsl_sql", &wide, "rows");
    assert!(pages > 1, "предел размера не сработал");
    assert_eq!(rows.len(), 1500);
    let unique: std::collections::HashSet<_> = rows.iter().collect();
    assert_eq!(unique.len(), 1500);
    let tree = args(
        json!({"repo": "py", "root": "shared", "direction": "callers", "max_depth": 2, "max_nodes": 200}),
    );
    let (edges, _) = walk(&mut server, "get_call_tree", &tree, "edges");
    assert_eq!(edges.len(), 46);
    for nodes in [1, 7, 23] {
        let mut paged = tree.clone();
        paged.insert("max_nodes".into(), json!(nodes));
        assert_eq!(
            walk(&mut server, "get_call_tree", &paged, "edges").0,
            edges,
            "max_nodes {nodes}"
        );
    }
    let forms = args(json!({"repo": "ut", "owner_full_name": "Catalog.Товары", "list": true}));
    assert_eq!(
        walk(&mut server, "get_form_handlers", &forms, "items")
            .0
            .len(),
        10
    );
    // Бюджет меньше одной записи: по записи на страницу, но до конца.
    let mut small = forms.clone();
    small.insert("max_response_bytes".into(), json!(2_100));
    let (rows, pages) = walk(&mut server, "get_form_handlers", &small, "items");
    assert_eq!(rows.len(), 10);
    assert!(pages > 1);
    // Свёрнутый ответ сам ведёт на первую страницу списка.
    let folded =
        args(json!({"repo": "ut", "owner_full_name": "Catalog.Товары", "max_response_bytes": 700}));
    let answer = server.call("get_form_handlers", &folded);
    let (_, next) = parse_call(
        page_of(&answer)["next_call"]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}")),
    );
    assert_eq!(next["list"], true);
    assert_eq!(
        walk(&mut server, "get_form_handlers", &next, "items")
            .0
            .len(),
        10
    );
    let objects = args(json!({"repo": "ut", "name_like": "Заказ", "names_only": true}));
    assert_eq!(
        walk(&mut server, "get_object_structure", &objects, "results")
            .0
            .len(),
        23
    );
    let summary = args(json!({"repo": "py", "path": "src/m01.py", "list": true}));
    assert_eq!(
        walk(&mut server, "get_file_summary", &summary, "items")
            .0
            .len(),
        5
    );
}

/// Смещение есть в схеме каждого инструмента, который обещает страницы, и набору
/// репозиториев в нём отказано с указанием, что делать.
#[test]
fn every_paged_tool_declares_offset() {
    let mut server = Server::start("schema");
    let tools = server.request("tools/list", json!({}))["result"]["tools"].take();
    for name in code_index_core::mcp::page::PAGED_TOOLS {
        let Some(tool) = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == *name)
        else {
            assert!(name.starts_with("git_"), "{name} нет в списке");
            continue;
        };
        assert!(
            tool["inputSchema"]["properties"]["offset"].is_object(),
            "{name}: нет offset"
        );
    }
    let refused = server.call(
        "grep_code",
        &args(json!({"repos": ["py", "ut"], "regex": "x", "offset": 5})),
    );
    assert!(
        refused["error"].to_string().contains("next_call"),
        "{refused}"
    );
}

/// Набор репозиториев: по вызову продолжения из каждой группы получается то же, что
/// одиночными запросами, — и там, где ответ оборван, и там, где очередь не дошла.
#[test]
fn repo_set_continues_in_every_repo() {
    let mut server = Server::start("set");
    let cases = [
        ("grep_code", json!({"regex": "shared|Проверить"}), "files"),
        ("grep_text", json!({"regex": "needle|Расч"}), "files"),
        ("list_files", json!({"pattern": "**/*m*"}), "result"),
        ("find_symbol", json!({"name": "Проверить"}), "functions"),
        ("find_symbol", json!({"name": "shared"}), "functions"),
        (
            "get_object_structure",
            json!({"name_like": "Заказ", "names_only": true}),
            "results",
        ),
    ];
    for (tool, base, key) in cases {
        for (limit, bytes) in [
            (1, None),
            (5, None),
            (30, None),
            (30, Some(3_000)),
            (30, Some(5_000)),
        ] {
            let mut set = args(base.clone());
            set.insert("repos".into(), json!(["py", "ut"]));
            set.insert("limit".into(), json!(limit));
            if let Some(bytes) = bytes {
                set.insert("max_response_bytes".into(), json!(bytes));
            }
            let answer = server.call(tool, &set);
            // Обязательные сведения больше бюджета: отказ тот же, что в 1.28.0.
            if bytes.is_some() && answer["error"].to_string().contains("max_response_bytes") {
                continue;
            }
            let groups = answer["result"]["repos"]
                .as_array()
                .unwrap_or_else(|| panic!("{tool} {set:?}: {answer}"))
                .clone();
            assert_eq!(groups.len(), 2, "{tool}: {answer}");
            for group in groups {
                let mut one = args(base.clone());
                one.insert("repo".into(), group["repo"].clone());
                let whole = server.call(tool, &one);
                if whole.get("error").is_some() || group["status"] == "error" {
                    continue;
                }
                let (whole, _) = walk(&mut server, tool, &one, key);
                let payload = &group["payload"];
                let page = page_of(payload);
                let shown = rows_of(payload, key);
                let what = format!("{tool} {base} limit {limit} {bytes:?}: {group}");
                let joined = if let Some(call) = page["next_call"].as_str() {
                    let (next_tool, next) = parse_call(call);
                    assert_eq!(next_tool, tool, "{what}");
                    assert!(next.get("repos").is_none(), "{what}");
                    [shown, walk(&mut server, tool, &next, key).0].concat()
                } else if let Some(call) = group["next_call"].as_str() {
                    let (_, next) = parse_call(call);
                    walk(&mut server, tool, &next, key).0
                } else if bytes.is_some() && !answer.to_string().contains("next_call") {
                    // Предельно малый бюджет: вызовы уступили место обязательным сведениям.
                    assert_eq!(answer["result"]["truncated"], true, "{what}");
                    continue;
                } else {
                    shown
                };
                assert_eq!(joined, whole, "{what}");
            }
        }
    }
    // Список и маска из одного репозитория — тоже набор: продолжение в его группе.
    for selector in [json!({"repos": ["py"]}), json!({"repo": "p*"})] {
        let mut set = args(json!({"regex": "shared", "limit": 5}));
        set.extend(args(selector));
        let answer = server.call("grep_code", &set);
        let group = &answer["result"]["repos"][0];
        let call = page_of(&group["payload"])["next_call"].clone();
        let (_, next) = parse_call(call.as_str().unwrap_or_else(|| panic!("{answer}")));
        assert_eq!(next["repo"], "py");
        let rest = walk(&mut server, "grep_code", &next, "files").0;
        assert_eq!(rows_of(&group["payload"], "files").len() + rest.len(), 46);
    }
}

/// Ответы без списка — нет такого имени, одно определение, подсказка: каждый инструмент
/// либо подтверждает смещение, либо пуст, либо объясняет отказ. По этому признаку
/// узел новой версии отличают от прежнего.
#[test]
fn every_answer_confirms_the_offset() {
    let mut server = Server::start("confirm");
    let calls = [
        (
            "search_function",
            json!({"repo": "py", "query": "нет_такого"}),
        ),
        ("search_class", json!({"repo": "py", "query": "нет_такого"})),
        ("search_text", json!({"repo": "py", "query": "нет_такого"})),
        ("grep_body", json!({"repo": "py", "pattern": "нет_такого"})),
        ("grep_text", json!({"repo": "py", "regex": "нет_такого"})),
        ("grep_code", json!({"repo": "py", "regex": "нет_такого"})),
        (
            "grep_code",
            json!({"repo": "py", "regex": "x", "path_glob": "нет/**"}),
        ),
        (
            "get_callers",
            json!({"repo": "py", "function_name": "нет_такого"}),
        ),
        (
            "get_callers",
            json!({"repo": "py", "function_name": "only_01"}),
        ),
        (
            "get_callees",
            json!({"repo": "py", "function_name": "нет_такого"}),
        ),
        ("get_imports", json!({"repo": "py", "module": "нет_такого"})),
        ("list_files", json!({"repo": "py", "pattern": "нет/**"})),
        ("find_symbol", json!({"repo": "py", "name": "нет_такого"})),
        ("find_symbol", json!({"repo": "py", "name": "only_01"})),
        ("get_function", json!({"repo": "py", "name": "нет_такого"})),
        ("get_function", json!({"repo": "py", "name": "only_01"})),
        ("get_class", json!({"repo": "py", "name": "нет_такого"})),
        // Имя есть, но на другом языке: ответ пустой, с подсказкой.
        (
            "get_function",
            json!({"repo": "py", "name": "only_01", "language": "bsl"}),
        ),
        (
            "get_class",
            json!({"repo": "py", "name": "Same", "language": "bsl"}),
        ),
        (
            "get_class",
            json!({"repo": "py", "name": "Same", "path_glob": "src/m01.py"}),
        ),
        ("get_call_tree", json!({"repo": "py", "root": "нет_такого"})),
        (
            "get_call_tree",
            json!({"repo": "ut", "root": "РассчитатьСкидку"}),
        ),
        ("get_file_summary", json!({"repo": "py", "path": "нет.py"})),
        (
            "get_file_summary",
            json!({"repo": "py", "path": "src/m01.py"}),
        ),
        ("search_terms", json!({"repo": "ut", "query": "неттакого"})),
        ("bsl_sql", json!({"repo": "ut", "sql": "SELECT 1"})),
        (
            "query_call_sites",
            json!({"repo": "ut", "callee": "НетТакого"}),
        ),
        (
            "query_call_sites",
            json!({"repo": "ut", "callee": "Проверить", "path": "CommonModules/Модуль01/Ext/Module.bsl"}),
        ),
        (
            "get_node_structure",
            json!({"repo": "ut", "name": "НетТакого"}),
        ),
        (
            "get_node_structure",
            json!({"repo": "ut", "name": "Проверить"}),
        ),
        (
            "get_form_handlers",
            json!({"repo": "ut", "owner_full_name": "Catalog.НетТакого"}),
        ),
        (
            "get_form_handlers",
            json!({"repo": "ut", "owner_full_name": "Catalog.Товары", "form_name": "Форма1"}),
        ),
        (
            "get_form_handlers",
            json!({"repo": "ut", "owner_full_name": "Catalog.Товары", "form_name": "НетФормы"}),
        ),
        (
            "get_dcs_schema",
            json!({"repo": "ut", "full_name": "Report.НетТакого"}),
        ),
        (
            "get_object_profile",
            json!({"repo": "ut", "full_name": "Catalog.НетТакого"}),
        ),
        (
            "get_object_profile",
            json!({"repo": "ut", "full_name": "Catalog.Товары"}),
        ),
        (
            "get_object_structure",
            json!({"repo": "ut", "name_like": "НетТакого"}),
        ),
        (
            "get_object_structure",
            json!({"repo": "ut", "name_like": "Заказ"}),
        ),
        (
            "posting_map",
            json!({"repo": "ut", "object": "Document.НетТакого"}),
        ),
        (
            "posting_map",
            json!({"repo": "ut", "object": "Document.Заказ01"}),
        ),
        (
            "get_register_writers",
            json!({"repo": "ut", "object": "Document.НетТакого"}),
        ),
        (
            "get_register_writers",
            json!({"repo": "ut", "object": "Catalog.Товары"}),
        ),
    ];
    let mut silent = Vec::new();
    for (tool, call) in calls {
        let mut call = args(call);
        call.insert("offset".into(), json!(100_000));
        let answer = server.call(tool, &call);
        let refused = |v: &Value| v.get("error").is_some() || v.get("status").is_some();
        let confirmed = page_of(&answer)["offset"] == 100_000;
        if !(confirmed || refused(&answer) || refused(&answer["result"])) {
            silent.push(format!("{tool} {call:?}: {answer}"));
        }
        assert!(!answer.to_string().contains("1.29.0"), "{tool}: {answer}");
    }
    assert!(silent.is_empty(), "{}", silent.join("\n"));
}

/// Дерево вызовов 1С листается тем же порядком, что и целиком.
#[test]
fn module_call_tree_opens_page_by_page() {
    let mut server = Server::start("tree");
    for (root, direction, count) in [
        ("РассчитатьСкидку", "callees", 120),
        ("Проверить", "callers", 120),
    ] {
        let tree = args(
            json!({"repo": "ut", "root": root, "direction": direction, "max_depth": 3, "max_nodes": 5000}),
        );
        let (whole, _) = walk(&mut server, "get_call_tree", &tree, "edges");
        assert_eq!(whole.len(), count, "{root}");
        for nodes in [1, 7, 60] {
            let mut paged = tree.clone();
            paged.insert("max_nodes".into(), json!(nodes));
            assert_eq!(
                walk(&mut server, "get_call_tree", &paged, "edges").0,
                whole,
                "{root}, max_nodes {nodes}"
            );
        }
    }
}

/// `limit` задаёт размер страницы и у тех инструментов, где раньше действовал только
/// для набора репозиториев.
#[test]
fn limit_sets_the_page_size_of_a_single_repo() {
    let mut server = Server::start("limit");
    for (tool, call, key) in [
        (
            "find_symbol",
            json!({"repo": "py", "name": "shared", "limit": 5}),
            "functions",
        ),
        (
            "get_object_structure",
            json!({"repo": "ut", "name_like": "Заказ", "names_only": true, "limit": 5}),
            "results",
        ),
    ] {
        let call = args(call);
        let first = server.call(tool, &call);
        assert_eq!(rows_of(&first, key).len(), 5, "{tool}: {first}");
        let (rows, pages) = walk(&mut server, tool, &call, key);
        assert_eq!((rows.len(), pages), (23, 5), "{tool}");
    }
}
