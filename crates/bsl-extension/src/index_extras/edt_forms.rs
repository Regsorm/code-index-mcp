use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

use super::{
    form_owner_from_dir, merged_form_handlers, rel_path, DirFilter, RepoScan, REPO_DEFAULT,
};
use crate::xml::edt_mdo::parse_mdo_form_handlers;

const INSERT_FORM: &str = "INSERT INTO metadata_forms
    (repo, owner_full_name, form_name, handlers_json, source_paths_json) VALUES (?, ?, ?, ?, ?)
    ON CONFLICT(repo, owner_full_name, form_name) DO UPDATE SET
      handlers_json = excluded.handlers_json, source_paths_json = excluded.source_paths_json,
      parse_errors_json = NULL";

type FormKey = (String, String);

pub(super) fn marker_root(path: &Path) -> Option<&Path> {
    let config_dir = path.parent()?;
    if path.file_name()? == "Configuration.mdo" && config_dir.file_name()? == "Configuration" {
        config_dir.parent()
    } else {
        None
    }
}

/// Форма объекта: `<Тип>/<Объект>/Forms/<Форма>/Form.form`.
/// Общая форма: `CommonForms/<Имя>/Form.form`.
fn location(path: &Path) -> Option<(FormKey, &Path, &Path)> {
    if path.file_name()? != "Form.form" {
        return None;
    }
    let form_dir = path.parent()?;
    let (owner, name) = form_owner_from_dir(form_dir)?;
    let object = if form_dir.parent()?.file_name()? == "CommonForms" {
        form_dir
    } else {
        form_dir.parent()?.parent()?
    };
    let src = object.parent()?.parent()?;
    Some(((owner, name.to_owned()), object, src))
}

/// Форма, которой принадлежит модуль `<папка формы>/Module.bsl`. Имя — как на диске,
/// без приведения к NFC: так же его пишет в `metadata_forms` [`location`].
pub(super) fn form_of_module(path: &Path) -> Option<FormKey> {
    let (owner, name) = form_owner_from_dir(path.parent()?)?;
    Some((owner, name.to_owned()))
}

fn object_descriptor(object: &Path) -> Option<PathBuf> {
    let name = object.file_name()?.to_str()?;
    Some(object.join(format!("{name}.mdo")))
}

fn form_file(object: &Path, folder: &str, name: &str) -> PathBuf {
    if folder == "CommonForms" {
        object.join("Form.form")
    } else {
        object.join("Forms").join(name).join("Form.form")
    }
}

fn merge_paths<'a>(
    repo: &Path,
    primary: &Path,
    paths: impl IntoIterator<Item = (&'a Path, &'a Path)>,
) -> Result<Option<(String, String)>> {
    let mut sources = Vec::new();
    let mut scope_single = false;
    for (form, src) in paths {
        match crate::xml::read_text(form) {
            Ok(content) => {
                scope_single |= src != primary;
                sources.push((rel_path(repo, form), parse_mdo_form_handlers(&content)));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!("edt form {}: {}", form.display(), error),
        }
    }
    (!sources.is_empty())
        .then(|| merged_form_handlers(sources, scope_single))
        .transpose()
}

pub(super) fn index(scan: &RepoScan, primary: &Path, conn: &Connection) -> Result<()> {
    let mut forms = BTreeMap::<FormKey, Vec<_>>::new();
    for path in &scan.edt_forms {
        let Some((key, object, src)) = location(path) else {
            continue;
        };
        if scan.edt_roots.contains(src) && object_descriptor(object).is_some_and(|p| p.is_file()) {
            forms.entry(key).or_default().push((path.as_path(), src));
        }
    }
    use rayon::prelude::*;
    let rows = forms
        .into_par_iter()
        .map(|(key, paths)| Ok((key, merge_paths(&scan.repo_root, primary, paths)?)))
        .collect::<Result<Vec<_>>>()?;
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM metadata_forms WHERE repo = ?", [REPO_DEFAULT])?;
    {
        let mut insert = tx.prepare(INSERT_FORM)?;
        for ((owner, name), row) in rows {
            if let Some((handlers, paths)) = row {
                insert.execute(params![REPO_DEFAULT, owner, name, handlers, paths])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// Обновляет только затронутые формы и возвращает их: рёбра обработчиков
/// пересчитываются только у них. Старый .mdo может исчезнуть раньше файлов форм,
/// поэтому при удалении владельца сверяем и записанные пути.
pub(super) fn update<'a>(
    repo: &Path,
    primary: &Path,
    conn: &Connection,
    forms: &[&PathBuf],
    objects: impl IntoIterator<Item = (&'a Path, &'a str, &'a str)>,
) -> Result<BTreeSet<FormKey>> {
    let filter = DirFilter::load(repo);
    let in_project = |path: &Path, src: &Path| {
        src.join("Configuration/Configuration.mdo").is_file() && filter.allows_file_path(repo, path)
    };
    let mut affected = BTreeMap::<FormKey, BTreeSet<PathBuf>>::new();
    for &path in forms {
        if let Some((key, _, src)) = location(path) {
            if in_project(path, src) {
                affected.entry(key).or_default().insert(path.clone());
            }
        }
    }
    for (mdo, folder, name) in objects {
        let Some(object) = mdo.parent() else { continue };
        let Some(src) = object.parent().and_then(Path::parent) else {
            continue;
        };
        if !in_project(mdo, src) {
            continue;
        }
        let owner = format!("{folder}.{name}");
        let mut names = BTreeSet::new();
        if mdo.is_file() {
            if folder == "CommonForms" {
                names.insert(name.to_owned());
            } else if let Ok(dirs) = std::fs::read_dir(object.join("Forms")) {
                names.extend(dirs.filter_map(|entry| {
                    let entry = entry.ok()?;
                    entry.file_type().ok()?.is_dir().then_some(())?;
                    entry.file_name().into_string().ok()
                }));
            }
        } else {
            let mut query = conn.prepare_cached(
                "SELECT form_name FROM metadata_forms WHERE repo = ? AND owner_full_name = ?",
            )?;
            names.extend(
                query
                    .query_map(params![REPO_DEFAULT, owner], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            );
        }
        for name in names {
            let path = form_file(object, folder, &name);
            affected
                .entry((owner.clone(), name))
                .or_default()
                .insert(path);
        }
    }
    let keys: BTreeSet<FormKey> = affected.keys().cloned().collect();
    if keys.is_empty() {
        return Ok(keys);
    }

    let tx = conn.unchecked_transaction()?;
    {
        let mut read = tx.prepare(
            "SELECT source_paths_json FROM metadata_forms
             WHERE repo = ? AND owner_full_name = ? AND form_name = ?",
        )?;
        let mut insert = tx.prepare(INSERT_FORM)?;
        let mut delete = tx.prepare(
            "DELETE FROM metadata_forms WHERE repo = ? AND owner_full_name = ? AND form_name = ?",
        )?;
        for ((owner, name), mut paths) in affected {
            let stored: Option<String> = read
                .query_row(params![REPO_DEFAULT, owner, name], |row| row.get(0))
                .optional()?;
            let previously_indexed: Vec<String> = stored
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or_default();
            if previously_indexed.is_empty() {
                if let Some((folder, object)) = owner.split_once('.') {
                    paths.insert(form_file(&primary.join(folder).join(object), folder, &name));
                }
            }
            paths.extend(previously_indexed.iter().map(|path| repo.join(path)));
            let live = paths.iter().filter_map(|path| {
                let (key, object, src) = location(path)?;
                (key.0 == owner
                    && key.1 == name
                    && in_project(path, src)
                    && object_descriptor(object).is_some_and(|p| p.is_file()))
                .then_some((path.as_path(), src))
            });
            if let Some((handlers, source_paths)) = merge_paths(repo, primary, live)? {
                insert.execute(params![REPO_DEFAULT, owner, name, handlers, source_paths])?;
            } else {
                delete.execute(params![REPO_DEFAULT, owner, name])?;
            }
        }
    }
    tx.commit()?;
    Ok(keys)
}
