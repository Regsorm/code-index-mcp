use code_index_core::indexer::Indexer;
use code_index_core::storage::Storage;
use serde_json::Value;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, UNIX_EPOCH};
use tempfile::TempDir;

/// Процесс без переменных `GIT_*` из окружения тестов, кроме настроек
/// `GIT_CONFIG*`: через `GIT_CONFIG_GLOBAL` и `GIT_CONFIG_NOSYSTEM` песочницы
/// сборки изолируют git от конфигурации машины. Оснастка намеренно не зависит
/// от проверяемого `git_tools::git_command`: если он перестанет снимать
/// переменные, тесты, запущенные из git-хука или `git rebase -x`, всё равно не
/// дойдут до репозитория, из которого их запустили. Имя сравнивается без учёта
/// регистра: в Windows `git_dir` и `GIT_DIR` - одна переменная.
fn clean_command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if name.starts_with("GIT_") && !name.starts_with("GIT_CONFIG") {
            cmd.env_remove(key);
        }
    }
    cmd
}

fn git(root: &Path, args: &[&str]) -> Output {
    let output = clean_command("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

struct Fixture {
    _temp: TempDir,
    src: PathBuf,
    dest: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("source");
        let dest = temp.path().join("destination");
        let home = temp.path().join("index-home");
        fs::create_dir(&src).unwrap();
        git(&src, &["init"]);
        fs::write(src.join("sample.py"), "def sample():\n    return 10\n").unwrap();
        git(&src, &["add", "."]);
        git(
            &src,
            &[
                "-c",
                "user.name=Example",
                "-c",
                "user.email=example@example.invalid",
                "commit",
                "-m",
                "Initial",
            ],
        );
        Self {
            _temp: temp,
            src,
            dest,
            home,
        }
    }

    fn index(&self) {
        fs::create_dir_all(self.src.join(".code-index")).unwrap();
        let mut storage = Storage::open_file(&self.src.join(".code-index/index.db")).unwrap();
        Indexer::new(&mut storage)
            .full_reindex(&self.src, false)
            .unwrap();
        storage.checkpoint_truncate().unwrap();
    }

    fn old_mtime(&self) {
        File::options()
            .write(true)
            .open(self.src.join("sample.py"))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_577_836_800))
            .unwrap();
    }

    fn run(&self, extra: &[&str]) -> (Output, Value) {
        self.run_with_env(extra, &[])
    }

    fn run_with_env(&self, extra: &[&str], env: &[(&str, &OsStr)]) -> (Output, Value) {
        let output = clean_command(env!("CARGO_BIN_EXE_code-index-copy"))
            .arg(&self.src)
            .arg(&self.dest)
            .args(extra)
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let report = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
            panic!(
                "stdout: {} stderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output, report)
    }

    fn assert_unchanged(&self) {
        let mut storage = Storage::open_file(&self.dest.join(".code-index/index.db")).unwrap();
        let result = Indexer::new(&mut storage)
            .full_reindex(&self.dest, false)
            .unwrap();
        assert_eq!(result.files_indexed, 0, "{result:?}");
        assert_eq!(result.files_deleted, 0, "{result:?}");
    }
}

#[test]
fn copy_keeps_index_unchanged() {
    let fixture = Fixture::new();
    fixture.old_mtime();
    fixture.index();
    let (output, report) = fixture.run(&[]);
    assert_eq!(output.status.code(), Some(0));
    assert!(report["db_transferred"].as_bool().unwrap());
    fixture.assert_unchanged();
}

#[test]
fn worktree_keeps_index_and_skips_hook() {
    let fixture = Fixture::new();
    fixture.old_mtime();
    fixture.index();
    let hook = fixture.src.join(".git/hooks/post-checkout");
    fs::write(&hook, "#!/bin/sh\ntouch hook-marker\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (output, report) = fixture.run(&["--worktree", "--branch", "copy-test"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(report["db_transferred"].as_bool().unwrap());
    assert!(!fixture.dest.join("hook-marker").exists());
    git(
        &fixture.src,
        &["rev-parse", "--verify", "refs/heads/copy-test"],
    );
    fixture.assert_unchanged();
}

/// Относительный приёмник отсчитывается от текущего каталога, а не от исходника.
#[test]
fn worktree_accepts_relative_destination() {
    let fixture = Fixture::new();
    fixture.old_mtime();
    fixture.index();
    let output = clean_command(env!("CARGO_BIN_EXE_code-index-copy"))
        .current_dir(fixture.src.parent().unwrap())
        .args([
            "source",
            "destination",
            "--worktree",
            "--branch",
            "copy-test",
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.src.join("destination").exists());
    fixture.assert_unchanged();
}

/// Запущенный из git-хука или `git rebase -x` процесс наследует `GIT_DIR`,
/// `GIT_WORK_TREE` или `GIT_INDEX_FILE` чужого репозитория. Копия всё равно
/// строится из источника, а тот репозиторий не меняется. Каждая переменная
/// проверяется отдельно, падение называет все сработавшие.
#[test]
fn inherited_git_variables_do_not_redirect_copy() {
    let failed: Vec<_> = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"]
        .into_iter()
        .filter(|var| std::panic::catch_unwind(|| copy_ignores_inherited(var)).is_err())
        .collect();
    assert!(failed.is_empty(), "переменные дошли до git: {failed:?}");
}

fn copy_ignores_inherited(var: &str) {
    let fixture = Fixture::new();
    fixture.index();
    let other = Fixture::new();
    fs::write(other.src.join("other.py"), "def other():\n    return 1\n").unwrap();
    git(&other.src, &["add", "other.py"]);
    let value = match var {
        "GIT_DIR" => other.src.join(".git"),
        "GIT_WORK_TREE" => other.src.clone(),
        _ => other.src.join(".git/index"),
    };
    let other_index = fs::read(other.src.join(".git/index")).unwrap();
    let (output, report) = fixture.run_with_env(
        &["--worktree", "--branch", "copy-test"],
        &[(var, value.as_os_str())],
    );
    assert_eq!(output.status.code(), Some(0), "{var}: {report}");
    assert!(
        fs::read(other.src.join(".git/index")).unwrap() == other_index,
        "{var}: индекс другого репозитория изменён"
    );
    assert!(!fixture.dest.join("other.py").exists(), "{var}");
    git(
        &fixture.src,
        &["rev-parse", "--verify", "refs/heads/copy-test"],
    );
    let branches = git(&other.src, &["branch", "--list", "copy-test"]);
    assert!(branches.stdout.is_empty(), "{var}");
    let worktrees = git(&other.src, &["worktree", "list", "--porcelain"]);
    let listed = String::from_utf8_lossy(&worktrees.stdout);
    assert_eq!(listed.matches("worktree ").count(), 1, "{var}: {listed}");
    fixture.assert_unchanged();
}

/// Контроль: настройки из окружения доходят до git, как и раньше. `git -c`
/// передаёт их потомкам через `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`
/// задаёт явно (так, например, передают `safe.directory`). Здесь заведомо
/// неверное значение `core.autocrlf` роняет первую же команду git, и копия
/// отказывает на проверках с сообщением git. `GIT_CONFIG_PARAMETERS` задан в
/// старом формате, который понимают все версии git; `GIT_CONFIG_COUNT` - с
/// git 2.31.
#[test]
fn inherited_git_configuration_still_reaches_git() {
    let cases: [&[(&str, &str)]; 2] = [
        &[("GIT_CONFIG_PARAMETERS", "'core.autocrlf=bogus'")],
        &[
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "core.autocrlf"),
            ("GIT_CONFIG_VALUE_0", "bogus"),
        ],
    ];
    for case in cases {
        let fixture = Fixture::new();
        let env: Vec<_> = case.iter().map(|(k, v)| (*k, OsStr::new(v))).collect();
        let (output, report) = fixture.run_with_env(&[], &env);
        assert_eq!(output.status.code(), Some(3), "{case:?}: {report}");
        assert_eq!(report["error"]["stage"], "checks", "{case:?}");
        let message = report["error"]["message"].as_str().unwrap();
        assert!(message.contains("core.autocrlf"), "{case:?}: {message}");
    }
}

fn marker_removed(worktree: bool) {
    let fixture = Fixture::new();
    fixture.old_mtime();
    let marker = "raresecrettokenquokka";
    fs::write(
        fixture.src.join("untracked.py"),
        format!("# {marker}\ndef {marker}():\n    return '{marker}'\n"),
    )
    .unwrap();
    fixture.index();
    let source_db = fs::read(fixture.src.join(".code-index/index.db")).unwrap();
    assert!(source_db
        .windows(marker.len())
        .any(|part| part == marker.as_bytes()));
    let args: &[&str] = if worktree {
        &["--worktree", "--branch", "copy-test"]
    } else {
        &[]
    };
    let (output, report) = fixture.run(args);
    assert_eq!(output.status.code(), Some(0));
    assert!(report["db_paths_removed"].as_u64().unwrap() >= 1);
    let storage = Storage::open_file(&fixture.dest.join(".code-index/index.db")).unwrap();
    assert!(storage.get_file_by_path("untracked.py").unwrap().is_none());
    drop(storage);
    for path in [
        fixture.dest.join(".code-index/index.db"),
        fixture.dest.join(".code-index/index.db-wal"),
    ] {
        if path.exists() {
            let bytes = fs::read(path).unwrap();
            assert!(!bytes
                .windows(marker.len())
                .any(|part| part == marker.as_bytes()));
        }
    }
}

#[test]
fn removes_untracked_from_copy_database() {
    marker_removed(false);
}

#[test]
fn removes_untracked_from_worktree_database() {
    marker_removed(true);
}

#[test]
fn modified_same_size_is_not_aligned() {
    let fixture = Fixture::new();
    fixture.old_mtime();
    fixture.index();
    fs::write(
        fixture.src.join("sample.py"),
        "def sample():\n    return 11\n",
    )
    .unwrap();
    fixture.index();
    let (output, report) = fixture.run(&["--worktree", "--branch", "copy-test"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(report["not_aligned_modified"].as_u64().unwrap() >= 1);
    assert_eq!(report["db_paths_stale"].as_u64(), Some(1));
    // Худший случай: правка в исходнике и копия пришлись на одну секунду —
    // время файла копии совпадает с записанным в базе. Файл всё равно должен
    // перечитаться: его строки в базе копии удалены.
    let src_mtime = fs::metadata(fixture.src.join("sample.py"))
        .unwrap()
        .modified()
        .unwrap();
    fs::File::options()
        .write(true)
        .open(fixture.dest.join("sample.py"))
        .unwrap()
        .set_modified(src_mtime)
        .unwrap();
    let mut storage = Storage::open_file(&fixture.dest.join(".code-index/index.db")).unwrap();
    let result = Indexer::new(&mut storage)
        .full_reindex(&fixture.dest, false)
        .unwrap();
    assert_eq!(result.files_indexed, 1, "{result:?}");
}

#[test]
fn missing_database_is_reported() {
    let fixture = Fixture::new();
    let (output, report) = fixture.run(&[]);
    assert_eq!(output.status.code(), Some(0));
    assert!(!report["db_transferred"].as_bool().unwrap());
    assert!(!report["db_note"].as_str().unwrap().is_empty());
    assert!(!fixture.dest.join(".code-index/index.db").exists());
}

#[test]
fn writes_parseable_configs() {
    let fixture = Fixture::new();
    let home = fixture.home.to_str().unwrap();
    let (output, report) = fixture.run(&[
        "--index-home",
        home,
        "--port",
        "8123",
        "--alias",
        "example",
        "--language",
        "python",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert!(report["configs_written"].as_bool().unwrap());
    let daemon = code_index_core::daemon_core::config::parse_str(
        &fs::read_to_string(fixture.home.join("daemon.toml")).unwrap(),
    )
    .unwrap();
    let serve = code_index_core::federation::config::parse_str(
        &fs::read_to_string(fixture.home.join("serve.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(daemon.cache_targets[0].url, "http://127.0.0.1:8123");
    assert_eq!(daemon.paths[0].alias.as_deref(), Some("example"));
    assert_eq!(daemon.paths[0].language.as_deref(), Some("python"));
    assert_eq!(
        daemon.paths[0].path.to_string_lossy().replace('\\', "/"),
        std::path::absolute(&fixture.dest)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/")
    );
    assert_eq!(serve.paths[0].alias, "example");
    assert_eq!(serve.paths[0].ip, "127.0.0.1");
    assert_eq!(serve.paths[0].port, Some(8123));
}

#[test]
fn occupied_destination_changes_nothing() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.dest).unwrap();
    fs::write(fixture.dest.join("keep.txt"), "keep").unwrap();
    let home = fixture.home.to_str().unwrap();
    let (output, _) = fixture.run(&[
        "--worktree",
        "--branch",
        "copy-test",
        "--index-home",
        home,
        "--port",
        "8123",
        "--alias",
        "example",
    ]);
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        fs::read_to_string(fixture.dest.join("keep.txt")).unwrap(),
        "keep"
    );
    assert!(!fixture.home.exists());
    let branch = clean_command("git")
        .arg("-C")
        .arg(&fixture.src)
        .args(["rev-parse", "--verify", "--quiet", "refs/heads/copy-test"])
        .output()
        .unwrap();
    assert!(!branch.status.success());
}

#[test]
fn rejects_subdirectory_and_non_git_source() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.src.join("subdir")).unwrap();
    let output = clean_command(env!("CARGO_BIN_EXE_code-index-copy"))
        .arg(fixture.src.join("subdir"))
        .arg(&fixture.dest)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["error"]["stage"],
        "checks"
    );
    let output = clean_command(env!("CARGO_BIN_EXE_code-index-copy"))
        .arg(fixture._temp.path())
        .arg(&fixture.dest)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
}

#[test]
fn failed_backup_rolls_back_worktree_and_branch() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.src.join(".code-index")).unwrap();
    fs::write(
        fixture.src.join(".code-index/index.db"),
        b"invalid sqlite bytes",
    )
    .unwrap();
    let (output, report) = fixture.run(&["--worktree", "--branch", "copy-test"]);
    assert_eq!(output.status.code(), Some(6));
    assert_eq!(report["error"]["stage"], "backup");
    assert!(!report["error"]["message"].as_str().unwrap().is_empty());
    assert!(!fixture.dest.exists());
    let branch = clean_command("git")
        .arg("-C")
        .arg(&fixture.src)
        .args(["rev-parse", "--verify", "--quiet", "refs/heads/copy-test"])
        .output()
        .unwrap();
    assert!(!branch.status.success());
}

/// Откат убирает только своё дерево. Запись о чужом, чья папка сейчас недоступна,
/// хранит правки, подготовленные в нём к коммиту.
#[test]
fn rollback_keeps_records_of_other_worktrees() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.src.join(".code-index")).unwrap();
    fs::write(fixture.src.join(".code-index/index.db"), b"invalid").unwrap();
    let away = fixture._temp.path().join("away");
    let elsewhere = fixture._temp.path().join("other");
    // Недоступная папка стояла в стороне и на месте самого приёмника.
    for (branch, other, stage) in [
        ("other-1", &elsewhere, "backup"),
        ("other-2", &fixture.dest, "copy"),
    ] {
        let path = other.to_string_lossy();
        git(&fixture.src, &["worktree", "add", "-b", branch, &path]);
        fs::write(other.join("sample.py"), "staged\n").unwrap();
        git(other, &["add", "."]);
        fs::rename(other, &away).unwrap();

        let (_, report) = fixture.run(&["--worktree", "--branch", "copy-test"]);
        assert_eq!(report["error"]["stage"], stage, "{report}");
        assert!(!fixture.dest.exists());

        fs::rename(&away, other).unwrap();
        let status = git(other, &["status", "--porcelain"]);
        assert_eq!(status.stdout, b"M  sample.py\n", "{branch}");
    }
}

/// Относительный приёмник: откат находит дерево там, где его создал git.
#[test]
fn rollback_removes_worktree_with_relative_destination() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.src.join(".code-index")).unwrap();
    fs::write(fixture.src.join(".code-index/index.db"), b"invalid").unwrap();
    let output = clean_command(env!("CARGO_BIN_EXE_code-index-copy"))
        .current_dir(fixture._temp.path())
        .args([
            "source",
            "destination",
            "--worktree",
            "--branch",
            "copy-test",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!fixture.dest.exists());
    assert!(!fixture.src.join("destination").exists());
    let worktrees = git(&fixture.src, &["worktree", "list", "--porcelain"]);
    let listed = String::from_utf8_lossy(&worktrees.stdout);
    assert_eq!(listed.matches("worktree ").count(), 1, "{listed}");
}

/// Остановка сигналом посреди копирования проходит обычный откат: ни файлов, ни
/// ветки не остаётся, и повторный запуск проходит (#214).
#[cfg(unix)]
#[test]
fn signal_rolls_back_a_partial_copy() {
    for worktree in [false, true] {
        let f = Fixture::new();
        for dir in 0..60 {
            let dir = f.src.join(format!("d{dir}"));
            fs::create_dir(&dir).unwrap();
            for file in 0..50 {
                fs::write(dir.join(format!("{file}.py")), "def f(): pass\n").unwrap();
            }
        }
        git(&f.src, &["add", "."]);
        git(
            &f.src,
            &[
                "-c",
                "user.name=Example",
                "-c",
                "user.email=example@example.invalid",
                "commit",
                "-m",
                "Many",
            ],
        );
        let command = || {
            let mut cmd = clean_command(env!("CARGO_BIN_EXE_code-index-copy"));
            cmd.arg(&f.src).arg(&f.dest);
            if worktree {
                cmd.args(["--worktree", "--branch", "copy"]);
            }
            cmd
        };
        let child = command()
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !f.dest.join("d1").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "копирование не началось"
            );
            std::thread::yield_now();
        }
        let pid = child.id().to_string();
        assert!(Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success());
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success(), "worktree={worktree}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            report["error"]["message"]
                .as_str()
                .unwrap()
                .contains("остановлено сигналом"),
            "{report}"
        );
        assert!(!f.dest.exists(), "worktree={worktree}");
        let branches = git(&f.src, &["branch", "--list", "copy"]);
        assert!(branches.stdout.is_empty());
        assert!(command().output().unwrap().status.success());
    }
}
