//! Повторный `index` после удаления `Configuration.xml` убирает метаданные 1С.
//!
//! Команда не знает языка папки и узнаёт его по этому же файлу, поэтому без него
//! прежние объекты конфигурации оставались в базе.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use code_index_core::storage::Storage;

const MODULE: &str = "CommonModules/Alpha/Ext/Module.bsl";

fn index(repo: &Path, home: &Path) {
    let out = Command::new(env!("CARGO_BIN_EXE_bsl-indexer"))
        .arg("index")
        .arg(repo)
        .env("CODE_INDEX_HOME", home)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn count(repo: &Path, table: &str) -> i64 {
    Storage::open_file(&repo.join(".code-index/index.db"))
        .unwrap()
        .conn()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

/// Конфигурация из двух объектов в новой папке; `module` - с модулем или без.
fn workspace(name: &str, module: bool) -> (PathBuf, PathBuf, PathBuf) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "removed-configuration-{name}-{}-{nanos}",
        std::process::id()
    ));
    let (repo, home) = (dir.join("repo"), dir.join("home"));
    std::fs::create_dir_all(repo.join("CommonModules/Alpha/Ext")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    if module {
        std::fs::write(
            repo.join(MODULE),
            "Процедура Run() Экспорт\nКонецПроцедуры\n",
        )
        .unwrap();
    }
    std::fs::write(
        repo.join("Configuration.xml"),
        "<MetaDataObject><Configuration><ChildObjects>\
         <CommonModule>Alpha</CommonModule><Catalog>Goods</Catalog>\
         </ChildObjects></Configuration></MetaDataObject>",
    )
    .unwrap();
    (dir, repo, home)
}

#[test]
fn metadata_is_removed_with_the_configuration_file() {
    let (dir, repo, home) = workspace("plain", true);
    index(&repo, &home);
    assert_eq!(count(&repo, "metadata_objects"), 2);
    index(&repo, &home);
    assert_eq!(count(&repo, "metadata_objects"), 2, "без правок");

    std::fs::remove_file(repo.join("Configuration.xml")).unwrap();
    index(&repo, &home);
    assert_eq!(count(&repo, "metadata_objects"), 0, "описания больше нет");
    assert_eq!(count(&repo, "functions"), 1, "код остаётся в индексе");

    // Слова оставшегося кода обновляются и дальше.
    std::fs::write(
        repo.join(MODULE),
        "Процедура Run() Экспорт\nКонецПроцедуры\n\nПроцедура Stop() Экспорт\nКонецПроцедуры\n",
    )
    .unwrap();
    index(&repo, &home);
    assert_eq!(count(&repo, "functions"), 2);
    assert_eq!(count(&repo, "procedure_enrichment"), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Слова всех процедур дала модель: посчитанных при индексации в базе нет.
#[test]
fn metadata_is_removed_from_a_fully_enriched_index() {
    let (dir, repo, home) = workspace("enriched", true);
    index(&repo, &home);
    let enriched = Storage::open_file(&repo.join(".code-index/index.db"))
        .unwrap()
        .conn()
        .execute(
            "UPDATE procedure_enrichment SET terms = 'слова модели', signature = 'gpt-x'",
            [],
        )
        .unwrap();
    assert_eq!(enriched, 1);

    std::fs::remove_file(repo.join("Configuration.xml")).unwrap();
    index(&repo, &home);
    assert_eq!(count(&repo, "metadata_objects"), 0);
    assert_eq!(
        count(&repo, "procedure_enrichment WHERE signature = 'gpt-x'"),
        1,
        "слова модели о живом файле остаются"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ни одной процедуры: в базе только объекты конфигурации.
#[test]
fn metadata_is_removed_without_any_procedures() {
    let (dir, repo, home) = workspace("no-code", false);
    index(&repo, &home);
    assert_eq!(count(&repo, "metadata_objects"), 2);

    std::fs::remove_file(repo.join("Configuration.xml")).unwrap();
    index(&repo, &home);
    assert_eq!(count(&repo, "metadata_objects"), 0);

    let _ = std::fs::remove_dir_all(&dir);
}
