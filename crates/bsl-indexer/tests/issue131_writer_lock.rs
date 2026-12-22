//! Issue #131: у одной базы индекса один писатель. Разовая команда `index`
//! отказывает до любых изменений базы, пока `index.lock` держит другой
//! владелец (демон или вторая команда), и не мешает независимым корням.

use std::fs::OpenOptions;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_bsl-indexer");

struct Ws {
    dir: PathBuf,
}

impl Ws {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("issue131-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(dir.join("home")).unwrap();
        Self { dir }
    }

    fn repo(&self, name: &str) -> PathBuf {
        let repo = self.dir.join(name);
        std::fs::create_dir_all(repo.join(".code-index")).unwrap();
        std::fs::write(repo.join("main.py"), "def alpha():\n    return 1\n").unwrap();
        repo
    }

    fn index(&self, repo: &PathBuf) -> Output {
        Command::new(BIN)
            .arg("index")
            .arg(repo)
            .arg("--force")
            .env("CODE_INDEX_HOME", self.dir.join("home"))
            .output()
            .unwrap()
    }
}

impl Drop for Ws {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("каталог теста оставлен: {}", self.dir.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn text(out: &Output) -> String {
    format!(
        "код {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn active_owner_refuses_before_touching_the_base() {
    let ws = Ws::new("busy");
    let repo = ws.repo("repo");
    let db = repo.join(".code-index").join("index.db");
    std::fs::write(&db, b"prior-base").unwrap();
    let guard = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(repo.join(".code-index").join("index.lock.lck"))
        .unwrap();
    guard.try_lock().unwrap();

    let out = ws.index(&repo);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("другой процесс"),
        "{}",
        text(&out)
    );
    // `--force` удалил бы базу, если бы отказ случился после этого шага.
    assert_eq!(std::fs::read(&db).unwrap(), b"prior-base");

    // Независимый корень индексируется, пока первый занят.
    let other = ws.repo("other");
    let out = ws.index(&other);
    assert!(out.status.success(), "{}", text(&out));

    drop(guard);
    // Владелец ушёл — индексация проходит.
    let out = ws.index(&repo);
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn inactive_owner_pid_file_does_not_block() {
    let ws = Ws::new("stale");
    let repo = ws.repo("repo");
    // PID-файл живого чужого номера (наш процесс) без блокировки ОС.
    std::fs::write(
        repo.join(".code-index").join("index.lock"),
        std::process::id().to_string(),
    )
    .unwrap();
    let out = ws.index(&repo);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!repo.join(".code-index").join("index.lock").exists());
}
