// Определение преобладающего языка репозитория по содержимому корня и
// дозапись результата обратно в `daemon.toml`.
//
// Назначение:
// 1. Миграция существующих установок code-index. У уже работающих пользователей
//    `daemon.toml` ещё не содержит поля `language` в `[[paths]]`; при первом
//    старте новой версии демон должен сам определить язык и заполнить поле,
//    чтобы пользователь не возился с ручной правкой конфига.
// 2. Подсказка оператору при добавлении нового репо без указания языка.
//
// Запись обратно использует `toml_edit`, а не `toml::Value` round-trip:
// `toml_edit` сохраняет комментарии, пустые строки и порядок ключей в
// исходном файле — для конфигурационного файла, который пользователь
// часто читает глазами, это критично.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};

/// Простая эвристика по корню репо: смотрит на сигнальные файлы
/// (`Configuration.xml` для 1С, `Cargo.toml` для Rust и т.д.).
/// Возвращает `Some(<язык>)` если уверены, иначе `None` — пусть
/// caller решает, fallback'ить ли по преобладанию расширений.
pub fn detect_by_root_markers(root: &Path) -> Option<&'static str> {
    // Порядок проверок — от самых точных к более общим.
    // Configuration.xml — однозначный признак выгрузки 1С.
    if root.join("Configuration.xml").is_file() {
        return Some("bsl");
    }
    if root.join("Cargo.toml").is_file() {
        return Some("rust");
    }
    if root.join("pyproject.toml").is_file() || root.join("setup.py").is_file() {
        return Some("python");
    }
    if root.join("go.mod").is_file() {
        return Some("go");
    }
    if root.join("pom.xml").is_file()
        || root.join("build.gradle").is_file()
        || root.join("build.gradle.kts").is_file()
    {
        return Some("java");
    }
    // package.json — общий маркер JS-экосистемы. Если рядом tsconfig.json —
    // это TypeScript-проект, иначе считаем JS.
    if root.join("package.json").is_file() {
        if root.join("tsconfig.json").is_file() {
            return Some("typescript");
        }
        return Some("javascript");
    }
    None
}

/// Сколько файлов известных расширений достаточно набрать, чтобы судить
/// о преобладающем языке. Дальше обход прекращается — полный проход по
/// дереву ради этой прикидки не нужен.
const MAJORITY_SAMPLE_CAP: usize = 4000;

/// Fallback: посчитать расширения файлов и выбрать язык с наибольшим
/// количеством.
///
/// Обход идёт по дереву, а не только по корню: в крупных проектах в корне
/// нередко нет ни одного исходника (у rocksdb весь код в подкаталогах), и
/// прикидка по одному уровню давала `None`. Выборка ограничена
/// [`MAJORITY_SAMPLE_CAP`] файлами — для определения преобладания хватает.
///
/// Если ни одного файла известного расширения не нашлось — `None`.
pub fn detect_by_extension_majority(root: &Path) -> Option<&'static str> {
    use std::collections::{HashMap, VecDeque};

    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    queue.push_back(root.to_path_buf());
    let mut counted = 0usize;

    'walk: while let Some(dir) = queue.pop_front() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                let skip = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|name| {
                        name.starts_with('.')
                            || crate::indexer::file_types::EXCLUDE_DIRS.contains(&name)
                    })
                    .unwrap_or(true);
                if !skip {
                    queue.push_back(path);
                }
                continue;
            }
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase());
            let lang = match ext.as_deref() {
                Some("py") => "python",
                Some("rs") => "rust",
                Some("go") => "go",
                Some("java") => "java",
                Some("js") | Some("jsx") => "javascript",
                Some("ts") | Some("tsx") => "typescript",
                Some("bsl") | Some("os") => "bsl",
                Some("php") | Some("php5") | Some("phtml") => "php",
                // `.h` в голосовании не участвует: расширение общее для C и
                // C++, язык проекта по нему не определить. Решают `.c` против
                // `.cpp`/`.cc`; однозначные C++-заголовки (`.hpp`) — тоже.
                Some("c") => "c",
                Some("cpp") | Some("cxx") | Some("cc") | Some("hpp") | Some("hxx") | Some("hh") => {
                    "cpp"
                }
                Some("cs") => "csharp",
                Some("rb") => "ruby",
                Some("swift") => "swift",
                _ => continue,
            };
            *counts.entry(lang).or_insert(0) += 1;
            counted += 1;
            if counted >= MAJORITY_SAMPLE_CAP {
                break 'walk;
            }
        }
    }
    counts.into_iter().max_by_key(|(_, c)| *c).map(|(l, _)| l)
}

/// Главный entry point: маркеры → fallback по расширениям → `None`.
pub fn detect_language(root: &Path) -> Option<&'static str> {
    detect_by_root_markers(root).or_else(|| detect_by_extension_majority(root))
}

/// Дописать `language = "..."` в нужную запись `[[paths]]` файла
/// `daemon.toml`, сохранив форматирование исходного файла.
///
/// `target_path` сравнивается с полем `path` каждой записи как строка,
/// без canonicalize — чтобы избежать неожиданной нормализации
/// `C:\` ↔ `\\?\C:\` на Windows. Совпадение должно быть точным.
///
/// Возвращает `Ok(true)` если запись найдена и обновлена, `Ok(false)`
/// если ни одна `[[paths]]` не совпала с `target_path` (caller решит,
/// нужен ли warning), `Err` — при I/O или ошибках парсинга.
pub fn write_language_back(
    daemon_toml_path: &Path,
    target_path: &Path,
    language: &str,
) -> Result<bool> {
    let text = fs::read_to_string(daemon_toml_path)
        .with_context(|| format!("Не удалось прочитать {}", daemon_toml_path.display()))?;

    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("Невалидный TOML в {}", daemon_toml_path.display()))?;

    let paths = doc
        .get_mut("paths")
        .ok_or_else(|| anyhow!("В {} отсутствует [[paths]]", daemon_toml_path.display()))?
        .as_array_of_tables_mut()
        .ok_or_else(|| {
            anyhow!(
                "В {} ключ `paths` не является массивом таблиц",
                daemon_toml_path.display()
            )
        })?;

    let target_str = target_path.to_string_lossy();
    let mut updated = false;
    for entry in paths.iter_mut() {
        let entry_path = match entry.get("path").and_then(|v| v.as_str()) {
            Some(s) => s,
            None => continue,
        };
        if entry_path == target_str {
            entry.insert("language", toml_edit::value(language));
            updated = true;
            break;
        }
    }

    if updated {
        replace_file(daemon_toml_path, &doc.to_string())
            .with_context(|| format!("Не удалось записать {}", daemon_toml_path.display()))?;
    }
    Ok(updated)
}

/// Записать файл настроек так, чтобы нехватка места не обрезала прежний:
/// новый текст пишется рядом и встаёт на место переименованием.
///
/// Если рядом создать файл нельзя или на место не встать (файл примонтирован
/// отдельно, папка закрыта на запись), пишем поверх, как раньше. Когда рядом нет
/// места, поверх писать нельзя: запись начинается с обрезки прежнего файла.
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    replace_file_with(path, text, |temporary| {
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(temporary)
    })
}

/// [`replace_file`], которому можно подменить создание временного файла.
fn replace_file_with(
    path: &Path,
    text: &str,
    create: impl Fn(&Path) -> std::io::Result<fs::File>,
) -> std::io::Result<()> {
    use std::io::{ErrorKind, Write};

    // Ссылка остаётся ссылкой: меняется файл, на который она указывает.
    let real = fs::canonicalize(path)?;
    // Закрытый на запись файл переименованием не подменяем.
    let permissions = fs::OpenOptions::new()
        .write(true)
        .open(&real)?
        .metadata()?
        .permissions();
    let mut name = real.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = real.with_file_name(name);
    let mut file = match create(&temporary) {
        Ok(file) => file,
        Err(e) if matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded) => {
            return Err(e)
        }
        Err(_) => return fs::write(&real, text),
    };
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.set_permissions(permissions))
        .and_then(|()| file.sync_all());
    drop(file);
    let result = match written {
        Ok(()) if fs::rename(&temporary, &real).is_ok() => return Ok(()),
        Ok(()) => fs::write(&real, text),
        Err(e) => Err(e),
    };
    let _ = fs::remove_file(&temporary);
    result
}

/// Удобный тип результата прохода auto-detect: какие репо
/// удалось определить, какие — нет (нуждаются в ручном указании).
#[derive(Debug, Default)]
pub struct AutoDetectResult {
    /// (path, detected_language) — успешно определены.
    pub detected: Vec<(PathBuf, &'static str)>,
    /// Пути, для которых ни маркеры, ни преобладание расширений
    /// не дали ответа. Caller выводит warning и пропускает.
    pub unresolved: Vec<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn touch(dir: &Path, name: &str) {
        let p = dir.join(name);
        std::fs::File::create(&p).unwrap();
    }

    #[test]
    fn detects_bsl_by_configuration_xml() {
        let tmp = TempDir::new().unwrap();
        touch(tmp.path(), "Configuration.xml");
        assert_eq!(detect_language(tmp.path()), Some("bsl"));
    }

    #[test]
    fn detects_rust_by_cargo_toml() {
        let tmp = TempDir::new().unwrap();
        touch(tmp.path(), "Cargo.toml");
        assert_eq!(detect_language(tmp.path()), Some("rust"));
    }

    #[test]
    fn detects_python_by_pyproject() {
        let tmp = TempDir::new().unwrap();
        touch(tmp.path(), "pyproject.toml");
        assert_eq!(detect_language(tmp.path()), Some("python"));
    }

    #[test]
    fn detects_typescript_when_tsconfig_present() {
        let tmp = TempDir::new().unwrap();
        touch(tmp.path(), "package.json");
        touch(tmp.path(), "tsconfig.json");
        assert_eq!(detect_language(tmp.path()), Some("typescript"));
    }

    #[test]
    fn detects_javascript_without_tsconfig() {
        let tmp = TempDir::new().unwrap();
        touch(tmp.path(), "package.json");
        assert_eq!(detect_language(tmp.path()), Some("javascript"));
    }

    #[test]
    fn falls_back_to_extension_majority() {
        let tmp = TempDir::new().unwrap();
        touch(tmp.path(), "a.py");
        touch(tmp.path(), "b.py");
        touch(tmp.path(), "c.go");
        // Маркеров нет, преобладают .py — должен вернуть python.
        assert_eq!(detect_language(tmp.path()), Some("python"));
    }

    /// Заголовки `.h` не голосуют: расширение общее для C и C++, и в
    /// C++-проекте их обычно больше, чем файлов реализации — иначе такой
    /// проект определялся бы как C.
    #[test]
    fn h_headers_do_not_vote_for_language() {
        let tmp = TempDir::new().unwrap();
        for name in ["a.h", "b.h", "c.h", "d.h"] {
            touch(tmp.path(), name);
        }
        touch(tmp.path(), "impl.cc");
        assert_eq!(
            detect_language(tmp.path()),
            Some("cpp"),
            "четыре .h против одного .cc — язык всё равно C++"
        );

        // Однозначные расширения голосуют как прежде
        let tmp2 = TempDir::new().unwrap();
        touch(tmp2.path(), "main.c");
        touch(tmp2.path(), "util.c");
        assert_eq!(detect_language(tmp2.path()), Some("c"));

        // Из одних только заголовков язык не определить
        let tmp3 = TempDir::new().unwrap();
        touch(tmp3.path(), "only.h");
        assert_eq!(detect_language(tmp3.path()), None);
    }

    /// В крупных проектах в корне часто нет ни одного исходника — весь код
    /// в подкаталогах (rocksdb). Прикидка обязана смотреть вглубь.
    #[test]
    fn extension_majority_looks_into_subdirectories() {
        let tmp = TempDir::new().unwrap();
        // В корне — только служебные файлы без известных расширений
        touch(tmp.path(), "Makefile");
        touch(tmp.path(), "LICENSE");
        let db = tmp.path().join("db").join("impl");
        fs::create_dir_all(&db).unwrap();
        for name in ["a.cc", "b.cc", "c.cc"] {
            touch(&db, name);
        }
        touch(&db, "a.h");
        assert_eq!(
            detect_language(tmp.path()),
            Some("cpp"),
            "исходники лежат в подкаталогах — язык всё равно должен определиться"
        );
    }

    /// Исключённые каталоги (зависимости, сборка) в голосовании не участвуют,
    /// иначе язык репо определялся бы по чужому коду.
    #[test]
    fn extension_majority_skips_excluded_dirs() {
        let tmp = TempDir::new().unwrap();
        touch(tmp.path(), "main.py");
        let vendored = tmp.path().join("node_modules").join("pkg");
        fs::create_dir_all(&vendored).unwrap();
        for name in ["a.js", "b.js", "c.js", "d.js"] {
            touch(&vendored, name);
        }
        assert_eq!(
            detect_language(tmp.path()),
            Some("python"),
            "node_modules не должен перевешивать собственный код"
        );
    }

    #[test]
    fn returns_none_for_empty_dir() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(detect_language(tmp.path()), None);
    }

    #[test]
    fn write_language_back_inserts_into_matching_entry() {
        let tmp = TempDir::new().unwrap();
        let toml_path = tmp.path().join("daemon.toml");
        let original = r#"# Комментарий должен сохраниться
[daemon]
http_port = 8009

[[paths]]
path = "/srv/repos/ut"
alias = "ut"

[[paths]]
path = "/srv/repos/foo"
"#;
        std::fs::File::create(&toml_path)
            .unwrap()
            .write_all(original.as_bytes())
            .unwrap();

        let updated = write_language_back(&toml_path, Path::new("/srv/repos/ut"), "bsl").unwrap();
        assert!(updated);

        let new_text = std::fs::read_to_string(&toml_path).unwrap();
        // Комментарий и существующие поля сохранены.
        assert!(new_text.contains("# Комментарий должен сохраниться"));
        assert!(new_text.contains("http_port = 8009"));
        // language добавлен только в первой записи.
        assert!(new_text.contains(r#"language = "bsl""#));

        // Проверяем что parse_str (через основной модуль config) принимает
        // обновлённый файл и видит новое поле.
        let cfg = super::super::config::parse_str(&new_text).unwrap();
        assert_eq!(cfg.paths[0].language.as_deref(), Some("bsl"));
        assert!(cfg.paths[1].language.is_none());
    }

    #[test]
    fn write_language_back_returns_false_when_no_match() {
        let tmp = TempDir::new().unwrap();
        let toml_path = tmp.path().join("daemon.toml");
        let original = r#"
[[paths]]
path = "/srv/repos/other"
"#;
        std::fs::File::create(&toml_path)
            .unwrap()
            .write_all(original.as_bytes())
            .unwrap();

        let updated =
            write_language_back(&toml_path, Path::new("/srv/repos/missing"), "bsl").unwrap();
        assert!(!updated);
    }

    /// Прежний файл не переписывается на месте: иначе нехватка места обрезала
    /// бы настройки. Вторая жёсткая ссылка показывает, что с ним стало.
    #[test]
    fn write_language_back_replaces_file_instead_of_truncating() {
        let tmp = TempDir::new().unwrap();
        let toml_path = tmp.path().join("daemon.toml");
        let previous = tmp.path().join("previous");
        let original = "[[paths]]\npath = \"/srv/repos/ut\"\n# конец\n";
        fs::write(&toml_path, original).unwrap();
        fs::hard_link(&toml_path, &previous).unwrap();

        assert!(write_language_back(&toml_path, Path::new("/srv/repos/ut"), "bsl").unwrap());

        assert_eq!(fs::read_to_string(&previous).unwrap(), original);
        let updated = fs::read_to_string(&toml_path).unwrap();
        assert!(updated.contains("language = \"bsl\""));
        assert!(updated.contains("# конец"));
        assert_eq!(
            fs::read_dir(tmp.path()).unwrap().count(),
            2,
            "временный файл остался"
        );
    }

    /// Нет места даже на временный файл - прежние настройки целы. Нет прав создать
    /// его рядом - пишем поверх.
    #[test]
    fn full_disk_does_not_truncate_the_file() {
        use std::io::ErrorKind;
        let tmp = TempDir::new().unwrap();
        let toml_path = tmp.path().join("daemon.toml");
        for (kind, expected) in [
            (ErrorKind::StorageFull, "old"),
            (ErrorKind::QuotaExceeded, "old"),
            (ErrorKind::PermissionDenied, "new"),
        ] {
            fs::write(&toml_path, "old").unwrap();
            let result = replace_file_with(&toml_path, "new", |_| Err(kind.into()));
            assert_eq!(result.is_ok(), expected == "new", "{kind:?}");
            assert_eq!(fs::read_to_string(&toml_path).unwrap(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_language_back_keeps_symlink_and_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real.toml");
        let link = tmp.path().join("daemon.toml");
        fs::write(&real, "[[paths]]\npath = \"/srv/repos/ut\"\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert!(write_language_back(&link, Path::new("/srv/repos/ut"), "bsl").unwrap());

        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(fs::read_to_string(&real).unwrap().contains("bsl"));
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
