//! Issue #136: отказ запуска демона (место занято другим владельцем, порт
//! занят) виден в журнале и в коде возврата, в том числе у родителя на Windows.
//!
//! Демон запускается настоящим бинарником с собственным `CODE_INDEX_HOME` во
//! временном каталоге. Рабочие базы и штатный демон не затрагиваются: в
//! конфиге нет ни одного `[[paths]]`.

use std::fs::OpenOptions;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_bsl-indexer");

struct Home {
    dir: PathBuf,
}

impl Home {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("issue136-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn write_config(&self, port: u16) {
        std::fs::write(
            self.dir.join("daemon.toml"),
            format!("[daemon]\nhttp_host = \"127.0.0.1\"\nhttp_port = {port}\n"),
        )
        .unwrap();
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default()
    }

    fn run(&self, detached_flag: bool) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.args(["daemon", "run"])
            .env("CODE_INDEX_HOME", &self.dir);
        if detached_flag {
            cmd.env("CODE_INDEX_DAEMON_DETACHED", "1");
        } else {
            cmd.env_remove("CODE_INDEX_DAEMON_DETACHED");
        }
        cmd.output().unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("каталог теста оставлен: {}", self.dir.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn describe(out: &Output, home: &Path) -> String {
    format!(
        "код {:?}\nstdout:\n{}\nstderr:\n{}\nжурнал:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
        std::fs::read_to_string(home.join("daemon.log")).unwrap_or_default()
    )
}

#[test]
fn occupied_port_fails_with_log_and_exit_code() {
    let home = Home::new("port");
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    home.write_config(busy.local_addr().unwrap().port());
    let out = home.run(true);
    assert!(!out.status.success(), "{}", describe(&out, &home.dir));
    assert!(
        home.log().contains("не удалось занять адрес"),
        "{}",
        describe(&out, &home.dir)
    );
    // Блокировка и PID-файл освобождены: повторный запуск на свободном порту
    // упирается уже не в устаревшего владельца.
    assert!(!home.dir.join("daemon.pid").exists());
}

#[test]
fn held_os_lock_refuses_second_daemon() {
    let home = Home::new("lock");
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    home.write_config(busy.local_addr().unwrap().port());
    // Живой владелец: блокировка ОС взята этим процессом. PID-файл указывает
    // на «чужой» номер — его содержимое не должно влиять на решение.
    std::fs::write(home.dir.join("daemon.pid"), "4294967295").unwrap();
    let guard = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.dir.join("daemon.pid.lck"))
        .unwrap();
    guard.try_lock().unwrap();
    let out = home.run(true);
    assert!(!out.status.success(), "{}", describe(&out, &home.dir));
    let log = home.log();
    assert!(log.contains("уже запущен"), "{}", describe(&out, &home.dir));
    assert!(
        !log.contains("не удалось занять адрес"),
        "отказ должен случиться до bind: {}",
        describe(&out, &home.dir)
    );
    // PID-файл владельца не тронут.
    assert_eq!(
        std::fs::read_to_string(home.dir.join("daemon.pid")).unwrap(),
        "4294967295"
    );
    drop(guard);
}

/// Родитель на Windows ждёт исхода запуска отвязанного клона и возвращает
/// его отказ своим кодом возврата.
#[cfg(windows)]
#[test]
fn windows_parent_reports_child_start_failure() {
    let home = Home::new("parent");
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    home.write_config(busy.local_addr().unwrap().port());
    let out = home.run(false);
    assert!(!out.status.success(), "{}", describe(&out, &home.dir));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("завершился при запуске"),
        "{}",
        describe(&out, &home.dir)
    );
}
