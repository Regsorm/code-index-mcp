//! Issue #101: открытая сессия `serve` по stdio обязана видеть фиксации в базе
//! индекса так же, как новая сессия, даже без сигнала `/invalidate` от демона.
//!
//! `index` и `serve --path` запускаются настоящим бинарником дочерними
//! процессами. `CODE_INDEX_HOME` с поддельным демоном (он только отвечает
//! `ready` на запрос статуса пути) передаётся им одним, окружение тестового
//! процесса не меняется.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_bsl-indexer");
const REPO: &str = "default";

/// Временный каталог с `home` (для `CODE_INDEX_HOME`) и `repo`. При падении
/// теста остаётся на диске для разбора.
struct Workspace {
    dir: PathBuf,
}

impl Workspace {
    /// `disk` — хранилище на диске (WAL), как у демона; иначе режим по
    /// умолчанию: `index` пишет базу целиком через `flush_to_disk`.
    fn new(name: &str, disk: bool) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("issue101-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::create_dir_all(dir.join("repo").join(".code-index")).unwrap();
        if disk {
            std::fs::write(
                dir.join("repo").join(".code-index").join("config.json"),
                r#"{"storage_mode":"disk"}"#,
            )
            .unwrap();
        }
        let ws = Self { dir };
        start_fake_daemon(&ws.home());
        ws
    }

    fn home(&self) -> PathBuf {
        self.dir.join("home")
    }

    fn repo(&self) -> PathBuf {
        self.dir.join("repo")
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.repo().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn remove(&self, rel: &str) {
        std::fs::remove_file(self.repo().join(rel)).unwrap();
    }

    /// Индексация папки тем же бинарником — так же пишет в базу и демон.
    fn index(&self) {
        let out = Command::new(BIN)
            .arg("index")
            .arg(self.repo())
            .env("CODE_INDEX_HOME", self.home())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "index завершился с {:?}\nstdout:\n{}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("каталог теста оставлен: {}", self.dir.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// Поддельный демон: на любой запрос отвечает статусом пути `ready`. `serve`
/// находит его по `$CODE_INDEX_HOME/daemon.json`.
fn start_fake_daemon(home: &Path) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(mut socket) = socket else { continue };
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request);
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
        "started_at": "2026-12-18T00:00:00Z"
    });
    std::fs::write(home.join("daemon.json"), info.to_string()).unwrap();
}

/// Сессия `serve --path` по stdio — как у клиента MCP.
struct Serve {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
}

impl Serve {
    fn start(ws: &Workspace) -> Self {
        let mut child = Command::new(BIN)
            .arg("serve")
            .arg("--path")
            .arg(ws.repo())
            .env("CODE_INDEX_HOME", ws.home())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut serve = Self {
            child,
            stdin,
            lines,
            next_id: 0,
        };
        serve.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "issue101", "version": "0"}
            }),
        );
        serve.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        serve
    }

    fn send(&mut self, value: Value) {
        writeln!(self.stdin, "{value}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(60))
                .expect("serve не ответил за 60 с");
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return value;
            }
        }
    }

    /// Вызов инструмента; возвращает текст ответа.
    fn call(&mut self, tool: &str, args: Value) -> String {
        let response = self.request("tools/call", json!({"name": tool, "arguments": args}));
        let text: String = response["result"]["content"]
            .as_array()
            .map(|items| items.iter().filter_map(|i| i["text"].as_str()).collect())
            .unwrap_or_default();
        if text.is_empty() {
            response.to_string()
        } else {
            text
        }
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Один и тот же набор вызовов: до фиксации, после неё в той же сессии и в
/// новой сессии. Возвращает ответы «после» для той же и новой сессии.
fn run_scenario(
    ws: &Workspace,
    calls: &[(&str, Value)],
    check_before: impl Fn(&[String]),
    commit: impl FnOnce(),
) -> (Vec<String>, Vec<String>) {
    ws.index();
    let mut session = Serve::start(ws);
    let ask = |serve: &mut Serve| -> Vec<String> {
        calls
            .iter()
            .map(|(tool, args)| serve.call(tool, args.clone()))
            .collect()
    };
    let before = ask(&mut session);
    eprintln!("ДО: {before:#?}");
    check_before(&before);

    commit();
    ws.index();

    let after = ask(&mut session);
    eprintln!("ПОСЛЕ, та же сессия: {after:#?}");
    let mut fresh = Serve::start(ws);
    let control = ask(&mut fresh);
    eprintln!("ПОСЛЕ, новая сессия: {control:#?}");
    (after, control)
}

const CONFIGURATION: &str = r#"<?xml version="1.0"?>
<MetaDataObject><Configuration><ChildObjects>
  <CommonModule>Alpha</CommonModule>
  <CommonModule>Beta</CommonModule>
  <CommonModule>Gamma</CommonModule>
</ChildObjects></Configuration></MetaDataObject>"#;

fn common_module_xml(name: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<MetaDataObject><CommonModule><Properties>
  <Name>{name}</Name>
  <Server>true</Server>
</Properties></CommonModule></MetaDataObject>"#
    )
}

/// BSL: `get_callers` без `callee_path_glob` собирает квалифицированные вызовы
/// `Alpha.Run()` через процессор надстройки и кэшируется отдельной веткой.
#[test]
fn bsl_open_session_sees_removed_and_added_callers() {
    let ws = Workspace::new("bsl", true);
    ws.write("Configuration.xml", CONFIGURATION);
    for name in ["Alpha", "Beta", "Gamma"] {
        ws.write(
            &format!("CommonModules/{name}.xml"),
            &common_module_xml(name),
        );
    }
    ws.write(
        "CommonModules/Alpha/Ext/Module.bsl",
        "Процедура Run() Экспорт\nКонецПроцедуры\n",
    );
    ws.write(
        "CommonModules/Beta/Ext/Module.bsl",
        "Процедура Other() Экспорт\nКонецПроцедуры\n",
    );
    let gamma = "CommonModules/Gamma/Ext/Module.bsl";
    ws.write(
        gamma,
        "Процедура CallDirect() Экспорт\n\tAlpha.Run();\nКонецПроцедуры\n\n\
         Процедура CallTwice() Экспорт\n\tAlpha.Run();\n\tAlpha.Run();\nКонецПроцедуры\n",
    );

    let calls = [
        ("get_callers", json!({"repo": REPO, "function_name": "Run"})),
        (
            "get_callers",
            json!({"repo": REPO, "function_name": "Run", "callee_path_glob": "CommonModules/Alpha/**"}),
        ),
        ("find_symbol", json!({"repo": REPO, "name": "CallDirect"})),
        (
            "list_files",
            json!({"repo": REPO, "path_prefix": "CommonModules/Gamma/"}),
        ),
    ];
    let (after, control) = run_scenario(
        &ws,
        &calls,
        |before| {
            assert!(before[0].contains("CallDirect"), "без glob: {}", before[0]);
            assert!(before[1].contains("CallDirect"), "с glob: {}", before[1]);
            assert!(before[2].contains("Gamma"), "{}", before[2]);
            assert!(before[3].contains("Module.bsl"), "{}", before[3]);
        },
        || {
            ws.remove(gamma);
            ws.write(
                "CommonModules/Beta/Ext/Module.bsl",
                "Процедура Other() Экспорт\nКонецПроцедуры\n\n\
                 Процедура CallNew() Экспорт\n\tAlpha.Run();\nКонецПроцедуры\n",
            );
        },
    );

    for (name, answers) in [("новая сессия", &control), ("та же сессия", &after)]
    {
        assert!(
            !answers[0].contains("CallDirect") && answers[0].contains("CallNew"),
            "{name}, get_callers без glob: {}",
            answers[0]
        );
        assert!(
            !answers[1].contains("CallDirect") && answers[1].contains("CallNew"),
            "{name}, get_callers с glob: {}",
            answers[1]
        );
        assert!(
            !answers[2].contains("Gamma"),
            "{name}, find_symbol: {}",
            answers[2]
        );
        assert!(
            !answers[3].contains("Module.bsl"),
            "{name}, list_files: {}",
            answers[3]
        );
    }
}

/// Контроль на Python: ядро без процессора надстройки, режим хранилища по
/// умолчанию.
#[test]
fn python_open_session_sees_removed_and_added_callers() {
    let ws = Workspace::new("python", false);
    ws.write("pyproject.toml", "[project]\nname = \"issue101\"\n");
    ws.write("alpha.py", "def run():\n    pass\n");
    ws.write(
        "gamma.py",
        "def call_direct():\n    run()\n\n\ndef call_twice():\n    run()\n",
    );

    let calls = [
        ("get_callers", json!({"repo": REPO, "function_name": "run"})),
        ("find_symbol", json!({"repo": REPO, "name": "call_direct"})),
        ("list_files", json!({"repo": REPO})),
    ];
    let (after, control) = run_scenario(
        &ws,
        &calls,
        |before| {
            assert!(before[0].contains("call_direct"), "{}", before[0]);
            assert!(before[1].contains("gamma.py"), "{}", before[1]);
            assert!(before[2].contains("gamma.py"), "{}", before[2]);
        },
        || {
            ws.remove("gamma.py");
            ws.write("delta.py", "def call_new():\n    run()\n");
        },
    );

    for (name, answers) in [("новая сессия", &control), ("та же сессия", &after)]
    {
        assert!(
            !answers[0].contains("call_direct") && answers[0].contains("call_new"),
            "{name}, get_callers: {}",
            answers[0]
        );
        assert!(
            !answers[1].contains("gamma.py"),
            "{name}, find_symbol: {}",
            answers[1]
        );
        assert!(
            !answers[2].contains("gamma.py") && answers[2].contains("delta.py"),
            "{name}, list_files: {}",
            answers[2]
        );
    }
}
