//! Приведение строк одного объекта к тому, что дал бы полный проход.
//!
//! Правило одно: строку индекса определяет файл, из которого она получена.
//! Перечень объектов — `Configuration.xml` областей, реквизиты и связи — XML
//! самого объекта, формы, модули и макеты — их собственные файлы. Поэтому
//! исчезнувшее описание объекта не уносит с собой данные других файлов: они не
//! менялись, и вернуть их вместе с описанием было бы некому (#158).

use crate::xml::configuration::parse_configuration_file;
use crate::xml::object_attributes::{parse_object_header_xml_labels, synonyms_json};
use anyhow::Result;
use code_index_core::indexer::form_bin::is_bsl_module;
use rusqlite::{params, OptionalExtension};
use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

use super::*;

/// Версии модулей из `ConfigDumpInfo.xml` по областям, общий кэш пачки.
pub(crate) type VersionCache = HashMap<PathBuf, HashMap<String, String>>;

/// Объекты из `Configuration.xml` всех областей: полное имя → вид. Читается один
/// раз на пачку и только когда нужен: объект новый, исчез или сменился состав.
pub(crate) struct ListedObjects<'a> {
    roots: &'a [PathBuf],
    cell: OnceCell<Option<HashMap<String, String>>>,
}

impl<'a> ListedObjects<'a> {
    pub(crate) fn new(roots: &'a [PathBuf]) -> Self {
        Self {
            roots,
            cell: OnceCell::new(),
        }
    }

    /// `None` — состав прочитать не удалось, судить по нему нельзя.
    fn get(&self) -> Option<&HashMap<String, String>> {
        self.cell
            .get_or_init(|| {
                let mut out = HashMap::new();
                for root in self.roots {
                    let path = root.join("Configuration.xml");
                    if let Some(reason) = crate::xml::file_damage(&path) {
                        tracing::warn!("состав конфигурации {}: {}", root.display(), reason);
                        return None;
                    }
                    match parse_configuration_file(&path) {
                        Ok(objects) => out.extend(
                            objects
                                .into_iter()
                                .map(|o| (o.full_name.nfc().collect(), o.meta_type)),
                        ),
                        Err(e) => {
                            tracing::warn!("состав конфигурации {}: {}", root.display(), e);
                            return None;
                        }
                    }
                }
                Some(out)
            })
            .as_ref()
    }
}

/// Привести строку объекта в `metadata_objects` к файлам на диске: перечень,
/// синоним (первый непустой, основа раньше расширений), подписи и владелец.
/// `attributes_json` ведёт [`update_object_attributes_for_object`].
///
/// Строка есть, пока объект назван в `Configuration.xml`, даже если его описания
/// нет; вложенной подсистемы там не бывает, её строку держит сам файл. Для уже
/// известного объекта состав не перечитывается, если не задан `recheck`: смену
/// состава отдельно ведёт [`sync_listed_objects`].
///
/// Возвращает `true`, если изменился синоним.
pub(crate) fn refresh_object_row(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[PathBuf],
    listed: &ListedObjects<'_>,
    xml_path: &Path,
    recheck: bool,
) -> Result<bool> {
    let Some((meta_type, mut full_name)) = object_full_name_any(xml_path) else {
        return Ok(false);
    };
    let Some(stem) = xml_path.file_stem().and_then(|s| s.to_str()) else {
        return Ok(false);
    };
    // Путь копии внутри области. У подсистемы он берётся целиком от папки
    // `Subsystems`, а имя — цепочкой родителей (#120): вложенная лежит глубже
    // и по листовому имени совпала бы с тёзкой из другого раздела.
    let rel_in_root: PathBuf = if meta_type == "Subsystem" {
        let Some(dir) = subsystems_dir_of(roots, xml_path) else {
            return Ok(false);
        };
        let Some(chain) = subsystem_full_name(&dir, xml_path) else {
            return Ok(false);
        };
        full_name = chain;
        match xml_path.strip_prefix(dir.parent().unwrap_or(&dir)) {
            Ok(rel) => rel.to_path_buf(),
            Err(_) => return Ok(false),
        }
    } else {
        match xml_path
            .parent()
            .and_then(|d| d.file_name())
            .and_then(|s| s.to_str())
        {
            Some(folder) => Path::new(folder).join(format!("{stem}.xml")),
            None => return Ok(false),
        }
    };

    let mut synonym: Option<String> = None;
    // Подписи по языкам (#123) — из той же копии, что и основной синоним, как в
    // полном проходе `index_object_synonyms`.
    let mut synonyms: Option<String> = None;
    let mut owner = String::new();
    let mut owner_is_base = false;
    let mut any_copy = false;
    for sub_root in roots {
        let Some(cand) = equivalent_path(&sub_root.join(&rel_in_root)) else {
            continue;
        };
        if !cand.is_file() {
            continue;
        }
        let Ok(content) = crate::xml::read_text(&cand) else {
            continue;
        };
        any_copy = true;
        if synonym.is_none() {
            if let Some((_mt, _nm, Some(s), labels)) = parse_object_header_xml_labels(&content) {
                if !s.is_empty() {
                    synonym = Some(s);
                    synonyms = synonyms_json(&labels);
                }
            }
        }
        if owner_is_base {
            continue;
        }
        if is_own_extension_object(repo_root, sub_root, &content) {
            // Тёзка в нескольких расширениях — за первым: оттуда же при слиянии
            // берутся типы реквизитов и синоним.
            if owner.is_empty() {
                owner = compute_extension_name(repo_root, sub_root);
            }
        } else {
            owner = String::new();
            owner_is_base = true;
        }
    }

    let known: Option<Option<String>> = conn
        .query_row(
            "SELECT synonym FROM metadata_objects WHERE repo = ?1 AND full_name = ?2",
            params![REPO_DEFAULT, &full_name],
            |r| r.get(0),
        )
        .optional()?;
    let nested = full_name.contains(".Subsystem.");
    let present = if nested {
        any_copy
    } else if known.is_some() && !recheck {
        true
    } else {
        match listed.get() {
            Some(set) => set.contains_key(&full_name),
            None => known.is_some() || any_copy,
        }
    };
    let changed = known.as_ref().is_some_and(|old| *old != synonym) || known.is_none();

    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    conn.execute("BEGIN", [])?;
    if present {
        conn.execute(
            "INSERT INTO metadata_objects \
             (repo, full_name, meta_type, name, synonym, synonyms_json, sub_config) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(repo, full_name) DO UPDATE SET \
                 meta_type = excluded.meta_type, \
                 name = excluded.name, \
                 synonym = excluded.synonym, \
                 synonyms_json = excluded.synonyms_json, \
                 sub_config = excluded.sub_config",
            params![
                REPO_DEFAULT,
                &full_name,
                meta_type,
                stem.nfc().collect::<String>(),
                synonym,
                synonyms,
                &owner
            ],
        )?;
        crate::schema::backfill_metadata_object_keys(conn)?;
    } else {
        conn.execute(
            "DELETE FROM metadata_objects WHERE repo = ?1 AND full_name = ?2",
            params![REPO_DEFAULT, &full_name],
        )?;
    }
    conn.execute("COMMIT", [])?;
    Ok(changed)
}

/// Перечень объектов после правки `Configuration.xml`: убрать тех, кого в составе
/// больше нет, и завести новых. Описание объекта могло прийти и раньше состава, и
/// позже него, поэтому новый объект сразу получает всё, что известно с диска.
/// Возвращает пути описаний заведённых и убранных объектов: синоним объекта входит в
/// слова процедур его модулей, а у общего макета от состава зависит схема.
pub(crate) fn sync_listed_objects(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[PathBuf],
    listed: &ListedObjects<'_>,
) -> Result<Vec<PathBuf>> {
    for root in roots {
        let path = root.join("Configuration.xml");
        note_file_damage(repo_root, conn, &path, ISSUE_CONFIGURATION, "Configuration")?;
    }
    let Some(set) = listed.get().filter(|_| !roots.is_empty()) else {
        return Ok(Vec::new());
    };
    let known: Vec<String> = conn
        .prepare(
            // Внешние обработки в состав конфигурации не входят, их ведёт свой слой.
            "SELECT full_name FROM metadata_objects WHERE repo = ?1 \
             AND meta_type NOT IN ('Template', 'ExternalDataProcessor', 'ExternalReport')",
        )?
        .query_map([REPO_DEFAULT], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    let mut missing: BTreeSet<&str> = set.keys().map(String::as_str).collect();
    let mut removed = Vec::new();
    let descriptor = |full_name: &str| {
        let (kind, name) = full_name.split_once('.')?;
        Some(
            roots[0]
                .join(plural_folder(kind)?)
                .join(format!("{name}.xml")),
        )
    };
    for name in &known {
        if !missing.remove(name.as_str()) && !name.contains(".Subsystem.") {
            conn.execute(
                "DELETE FROM metadata_objects WHERE repo = ?1 AND full_name = ?2",
                params![REPO_DEFAULT, name],
            )?;
            removed.extend(descriptor(name));
        }
    }
    let mut added = Vec::new();
    for full_name in missing {
        let meta_type = set[full_name].as_str();
        let Some(name) = full_name.split_once('.').map(|(_, name)| name) else {
            continue;
        };
        conn.execute(
            "INSERT OR IGNORE INTO metadata_objects (repo, full_name, meta_type, name, sub_config) \
             VALUES (?1, ?2, ?3, ?4, '')",
            params![REPO_DEFAULT, full_name, meta_type, name],
        )?;
        added.extend(descriptor(full_name));
    }
    crate::schema::backfill_metadata_object_keys(conn)?;
    conn.execute("COMMIT", [])?;
    for path in &added {
        refresh_object_row(repo_root, conn, roots, listed, path, false)?;
        update_object_attributes_for_object(repo_root, conn, roots, path)?;
    }
    added.append(&mut removed);
    Ok(added)
}

/// Проиндексированные `.bsl` под папкой `dir` (путь относительно репозитория).
pub(crate) fn modules_under(conn: &rusqlite::Connection, dir: &str) -> Result<Vec<String>> {
    // Двоичный диапазон: за косой чертой сразу идёт ноль.
    let mut stmt =
        conn.prepare_cached("SELECT path FROM files WHERE path >= ?1 AND path < ?2 ORDER BY path")?;
    let paths = stmt
        .query_map(params![format!("{dir}/"), format!("{dir}0")], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(paths
        .into_iter()
        .filter(|p| is_bsl_module(Path::new(p)))
        .collect())
}

/// Пересобрать строки `metadata_modules` перечисленных `.bsl`: их идентификатор
/// берётся из описания объекта или формы, и сменить его может правка XML без
/// правки модуля (#164). Возвращает модули, у которых строка изменилась.
pub(crate) fn refresh_module_rows(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    modules: &[String],
    versions: &mut VersionCache,
) -> Result<Vec<String>> {
    let mut changed = Vec::new();
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    let no_versions = HashMap::new();
    for path in modules {
        // Версию задаёт идентификатор владельца, а разбор описи большой области —
        // сотня миллисекунд. Идентификатор прежний — опись не нужна: её собственную
        // правку ведёт `sync_module_versions`.
        let file = repo_root.join(path);
        // Описание владельца переживает удаление модуля, поэтому сам файл проверяется
        // отдельно: событие о его удалении могло потеряться.
        let on_disk = file.is_file();
        let probe = on_disk
            .then(|| build_module_row_prefilled(repo_root, &file, &no_versions, None))
            .flatten();
        if let Some(row) = &probe {
            if module_row_kept(conn, path, row)? {
                continue;
            }
        }
        let row = on_disk
            .then(|| build_module_row(repo_root, &file, versions, None))
            .flatten();
        if replace_module_row(conn, path, row.as_ref())? {
            changed.push(path.clone());
        }
    }
    conn.execute("COMMIT", [])?;
    Ok(changed)
}

/// Собственные модули объекта и модули его команд во всех областях. Модули форм
/// сюда не входят: их идентификатор — в описании формы.
pub(crate) fn own_modules(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[PathBuf],
    xml_path: &Path,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for dir in object_dirs(repo_root, roots, xml_path) {
        for part in ["Ext", "Commands"] {
            out.extend(modules_under(conn, &format!("{dir}/{part}"))?);
        }
    }
    Ok(out)
}

/// Все модули объекта с формами: слова их процедур включают синоним объекта.
pub(crate) fn all_modules(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[PathBuf],
    xml_path: &Path,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for dir in object_dirs(repo_root, roots, xml_path) {
        out.extend(modules_under(conn, &dir)?);
    }
    Ok(out)
}

/// Папки объекта во всех областях относительно репозитория.
fn object_dirs(repo_root: &Path, roots: &[PathBuf], xml_path: &Path) -> Vec<String> {
    let folder = xml_path.parent().and_then(|d| d.file_name());
    let (Some(folder), Some(stem)) = (folder, xml_path.file_stem()) else {
        return Vec::new();
    };
    roots
        .iter()
        .map(|root| rel_path(repo_root, &root.join(folder).join(stem)))
        .collect()
}

/// Версии модулей области после смены её описи: сама правка описи `.bsl` не
/// трогает, а отладчик сверяет именно версию.
pub(crate) fn sync_module_versions(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    area_root: &Path,
) -> Result<()> {
    let fresh = crate::xml::config_dump_info::parse_config_dump_info(area_root)?;
    let area = compute_extension_name(repo_root, area_root);
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    let rows: Vec<(i64, String, Option<String>)> = conn
        .prepare(
            "SELECT id, object_id, config_version FROM metadata_modules \
             WHERE repo = ?1 AND extension_name = ?2",
        )?
        .query_map(params![REPO_DEFAULT, &area], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, object_id, version) in rows {
        let current = fresh.get(&object_id);
        if current != version.as_ref() {
            conn.execute(
                "UPDATE metadata_modules SET config_version = ?2 WHERE id = ?1",
                params![id, current],
            )?;
        }
    }
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Привести все строки объекта к диску, когда он исчез из описи области.
///
/// Удаления файлов приходят своими событиями, но опись — сигнал надёжнее: её
/// правку наблюдатель не теряет. Поэтому сверяются и формы, макеты и модули.
/// Связи других объектов с этим остаются, пока на него ссылаются их файлы.
/// Возвращает `true`, если объект остался в перечне; в `stats` кладёт формы и модули,
/// чьи рёбра в графе надо пересобрать.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resync_object(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[PathBuf],
    listed: &ListedObjects<'_>,
    full_name: &str,
    meta_type: &str,
    name: &str,
    versions: &mut VersionCache,
    stats: &mut ReconcileStats,
) -> Result<bool> {
    let (Some(folder), Some(first)) = (plural_folder(meta_type), roots.first()) else {
        return Ok(true);
    };
    // Вложенная подсистема лежит по цепочке родителей (#120):
    // `Subsystem.A.Subsystem.B` → `Subsystems/A/Subsystems/B.xml`.
    let rel = match full_name
        .strip_prefix("Subsystem.")
        .filter(|_| meta_type == "Subsystem")
    {
        Some(chain) => format!(
            "Subsystems/{}.xml",
            chain.replace(".Subsystem.", "/Subsystems/")
        ),
        None => format!("{folder}/{name}.xml"),
    };
    let xml_path = first.join(&rel);
    let synonym_changed = refresh_object_row(repo_root, conn, roots, listed, &xml_path, true)?;
    update_object_attributes_for_object(repo_root, conn, roots, &xml_path)?;
    update_data_links_for_object(conn, roots, &xml_path)?;
    let modules = object_module_paths(repo_root, conn, roots, &xml_path)?;
    stats.module_names.extend(module_names(conn, &modules)?);
    let rows_changed = refresh_module_rows(repo_root, conn, &modules, versions)?;
    stats.touched_modules.extend(rows_changed);
    if synonym_changed {
        for module in all_modules(repo_root, conn, roots, &xml_path)? {
            update_procedure_terms_for_file(repo_root, conn, &repo_root.join(module))?;
        }
    }

    let object_dir = first.join(folder).join(name);
    let forms: Vec<String> = conn
        .prepare("SELECT form_name FROM metadata_forms WHERE repo = ?1 AND owner_full_name = ?2")?
        .query_map(params![REPO_DEFAULT, format!("{folder}.{name}")], |r| {
            r.get(0)
        })?
        .collect::<rusqlite::Result<_>>()?;
    for form in forms {
        let dir = if folder == "CommonForms" {
            object_dir.clone()
        } else {
            object_dir.join("Forms").join(&form)
        };
        update_metadata_forms_for_file(repo_root, conn, roots, &dir.join("Ext/Form.xml"))?;
        stats
            .touched_forms
            .insert((format!("{folder}.{name}"), form));
    }
    let prefix = format!("{full_name}.Template.");
    let templates: Vec<String> = conn
        .prepare(
            "SELECT full_name FROM metadata_objects \
             WHERE repo = ?1 AND meta_type = 'Template' AND full_name LIKE ?2 ESCAPE '\\'",
        )?
        .query_map(
            params![REPO_DEFAULT, format!("{}%", like_escape(&prefix))],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;
    for template in templates {
        let Some(name) = template.strip_prefix(&prefix) else {
            continue;
        };
        let path = object_dir.join("Templates").join(format!("{name}.xml"));
        update_object_template_for_file(repo_root, conn, roots, &path)?;
    }
    Ok(lookup_object_meta(conn, full_name).is_some())
}
