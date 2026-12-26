//! Внешние обработки и отчёты (#202): объекты вне состава конфигурации.
//!
//! Поддержаны две раскладки:
//!   * `<Папка>/<Имя>.xml` с корнем `<ExternalReport>` или `<ExternalDataProcessor>`
//!     и каталогом `<Папка>/<Имя>/` — так их выгружает Конфигуратор;
//!   * `<Папка>/ExternalDataProcessor.json` (или `ExternalReport.json`), рядом свой
//!     `Configuration.xml` без состава и описание
//!     `DataProcessors|Reports/<Имя>/<Имя>.xml` — разобранные `.epf` и `.erf`.
//!
//! Имена вида `ExternalReport.<Имя>` с объектами конфигурации не смешиваются.
//! Если имя носят несколько обработок, к каждой добавляется папка:
//! `ExternalReport.<Имя> (<папка>)`.
//!
//! После правки целиком пересобираются папки затронутых обработок и папки их тёзок,
//! тем же кодом, что при полном проходе.

use code_index_core::indexer::form_bin::is_bsl_module;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use unicode_normalization::UnicodeNormalization;

use super::*;
use crate::module_constants::{module_type_by_filename, property_id_by_type};
use crate::xml::forms::parse_form_file;
use crate::xml::object_attributes::{
    parse_object_attributes_xml, parse_object_header_xml_labels, parse_object_structure_content,
    synonyms_json, DataLinkEdge, SynonymLabels,
};
use crate::xml::object_uuid::{
    extract_command_uuid_from_str, extract_form_uuid_any_from_file, extract_object_uuid_from_str,
};

/// Файл, по которому узнаётся папка разобранной обработки, и вид объекта.
const MARKERS: [(&str, &str); 2] = [
    ("ExternalDataProcessor.json", "ExternalDataProcessor"),
    ("ExternalReport.json", "ExternalReport"),
];

/// Модуль объекта в разобранной обработке: лежит в самой папке, а не в `Ext`.
const UNPACKED_MODULE: &str = "ExternalDataProcessor.obj.bsl";

/// Папка разобранной внешней обработки. Свой `Configuration.xml` областью
/// выгрузки её не делает: состава в нём нет.
pub(crate) fn is_unpacked_area(dir: &Path) -> bool {
    MARKERS.iter().any(|(file, _)| dir.join(file).is_file())
}

pub(crate) fn is_marker_file(name: &str) -> bool {
    MARKERS.iter().any(|(file, _)| *file == name)
}

/// Вид внешнего объекта из корня описания Конфигуратора. Читается только начало
/// файла: корень стоит сразу за `<MetaDataObject …>`.
fn external_root(path: &Path) -> Option<&'static str> {
    use std::io::Read;
    let mut head = Vec::with_capacity(4096);
    std::fs::File::open(path)
        .ok()?
        .take(4096)
        .read_to_end(&mut head)
        .ok()?;
    let head = String::from_utf8_lossy(&head);
    MARKERS
        .iter()
        .map(|(_, kind)| *kind)
        .find(|kind| head.contains(&format!("<{kind} ")) || head.contains(&format!("<{kind}>")))
}

/// Каталог объекта (`<…>/<Имя>`, где лежат `Forms`, `Templates`, `Ext`) принадлежит
/// внешней обработке. Решает только диск: точечные ветки знают один путь.
pub(crate) fn is_external_object_dir(object_dir: &Path) -> bool {
    let Some(parent) = object_dir.parent() else {
        return false;
    };
    let folder = parent.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if matches!(folder, "DataProcessors" | "Reports") {
        return parent.parent().is_some_and(is_unpacked_area);
    }
    if ALL_OBJECT_FOLDERS.iter().any(|(name, _)| *name == folder) {
        return false;
    }
    let Some(name) = object_dir.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    external_root(&parent.join(format!("{name}.xml"))).is_some()
}

struct External {
    kind: &'static str,
    /// Имя из описания, у повторов — с папкой в скобках.
    name: String,
    /// Имя без папки в нижнем регистре: по нему находятся тёзки.
    key: String,
    synonym: Option<String>,
    synonyms: SynonymLabels,
    descriptor: PathBuf,
    /// Каталог объекта: формы, макеты и модули.
    dir: PathBuf,
    /// Папка обработки: по ней различаются повторы.
    area: PathBuf,
    /// Модуль объекта вне каталога объекта (разобранная обработка).
    module: Option<PathBuf>,
    content: String,
}

impl External {
    fn read(descriptor: &Path) -> Option<Self> {
        let parent = descriptor.parent()?;
        let stem = descriptor.file_stem()?.to_str()?;
        let folder = parent.parent().and_then(|dir| dir.file_name());
        let unpacked = parent.file_name()?.to_str()? == stem
            && folder
                .and_then(|s| s.to_str())
                .is_some_and(|name| matches!(name, "DataProcessors" | "Reports"));
        let (kind, dir, area) = if unpacked {
            let area = parent.parent()?.parent()?;
            let (_, kind) = MARKERS.iter().find(|(file, _)| area.join(file).is_file())?;
            (*kind, parent.to_path_buf(), area.to_path_buf())
        } else {
            (
                external_root(descriptor)?,
                descriptor.with_extension(""),
                parent.to_path_buf(),
            )
        };
        let content = match crate::xml::read_text(descriptor) {
            Ok(content) => content,
            Err(e) => {
                tracing::warn!("внешняя обработка {}: {}", descriptor.display(), e);
                return None;
            }
        };
        let (_, name, synonym, synonyms) = parse_object_header_xml_labels(&content)?;
        let module = unpacked
            .then(|| area.join(UNPACKED_MODULE))
            .filter(|path| path.is_file());
        let name: String = name.nfc().collect();
        Some(Self {
            kind,
            key: name_key(&name),
            name,
            synonym,
            synonyms,
            descriptor: descriptor.to_path_buf(),
            dir,
            area,
            module,
            content,
        })
    }

    fn full_name(&self) -> String {
        format!("{}.{}", self.kind, self.name)
    }

    /// Владелец форм и модулей: вид во множественном числе, как у прочих объектов.
    fn owner_key(&self) -> String {
        format!("{}s.{}", self.kind, self.name)
    }
}

/// Внешние обработки из просмотренных папок по порядку путей. `areas` оставляет
/// только обработки этих папок: внутри одной бывает другая.
fn discover(scan: &RepoScan, areas: Option<&BTreeSet<String>>) -> Vec<External> {
    use rayon::prelude::*;
    let mut paths: Vec<&PathBuf> = scan.loose_xmls.iter().collect();
    paths.sort();
    let mut found: Vec<External> = paths
        .into_par_iter()
        .filter_map(|path| External::read(path))
        .filter(|item| areas.is_none_or(|a| a.contains(&rel_path(&scan.repo_root, &item.area))))
        .collect();
    let mut count: BTreeMap<(&'static str, String), usize> = BTreeMap::new();
    for item in &found {
        *count.entry((item.kind, item.key.clone())).or_default() += 1;
    }
    for item in &mut found {
        if count[&(item.kind, item.key.clone())] > 1 {
            let folder: String = rel_path(&scan.repo_root, &item.area).nfc().collect();
            item.name = format!("{} ({folder})", item.name);
        }
    }
    found
}

fn name_key(name: &str) -> String {
    crate::tools::name_key(name)
}

/// Формы внешних обработок в `metadata_forms`: по ним пересчитываются рёбра
/// обработчиков.
fn stored_forms(conn: &Connection) -> rusqlite::Result<BTreeSet<(String, String)>> {
    conn.prepare_cached(
        "SELECT owner_full_name, form_name FROM metadata_forms \
         WHERE repo = ?1 AND (owner_full_name LIKE 'ExternalDataProcessors.%' \
                              OR owner_full_name LIKE 'ExternalReports.%')",
    )?
    .query_map([REPO_DEFAULT], |r| Ok((r.get(0)?, r.get(1)?)))?
    .collect()
}

/// Строки модулей внешних обработок: файл и всё, что о нём записано.
fn stored_modules(conn: &Connection) -> rusqlite::Result<BTreeSet<(String, String, String)>> {
    conn.prepare_cached(
        "SELECT code_path, full_name, object_id || ' ' || extension_name FROM metadata_modules \
         WHERE repo = ?1 AND (object_name GLOB 'ExternalReports.*' \
                              OR object_name GLOB 'ExternalDataProcessors.*')",
    )?
    .query_map([REPO_DEFAULT], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
    .collect()
}

/// Что изменила пересборка слоя: от этого зависят рёбра графа вызовов.
#[derive(Default)]
pub(crate) struct ExternalsChange {
    /// Формы, чьи рёбра обработчиков нужно пересчитать: прежние и новые.
    pub(crate) forms: BTreeSet<(String, String)>,
    /// Модули, у которых сменилась, появилась или исчезла строка.
    pub(crate) modules: BTreeSet<String>,
    /// Прежние имена этих модулей.
    pub(crate) module_names: BTreeSet<String>,
}

/// Собрать слой внешних обработок заново: перечень, структура, связи, макеты,
/// формы и модули. Схемы компоновки полный проход разбирает следующей фазой.
pub(crate) fn index_externals(scan: &RepoScan, conn: &Connection) -> Result<()> {
    let externals = discover(scan, None);
    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    conn.execute("BEGIN", [])?;
    for (table, column) in [
        ("metadata_objects", "full_name"),
        ("data_links", "from_object"),
        ("dcs_schemas", "owner_full_name"),
        ("dcs_datasets", "template_full_name"),
        ("metadata_forms", "owner_full_name"),
        ("metadata_modules", "object_name"),
    ] {
        // Имена во множественном числе — у форм и модулей.
        conn.execute(
            &format!(
                "DELETE FROM {table} WHERE repo = ?1 \
                 AND ({column} GLOB 'ExternalReport*.*' OR {column} GLOB 'ExternalDataProcessor*.*')"
            ),
            [REPO_DEFAULT],
        )?;
    }
    migrate_metadata_modules_key(conn)?;
    insert_externals(scan, conn, &externals)?;
    conn.execute("COMMIT", [])?;
    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        externals.len() as u64,
        "объект",
        "объекта",
        "объектов",
    ));
    Ok(())
}

/// Обработка из перечня.
struct Stored {
    full_name: String,
    /// Вид и имя без папки: по ним находятся тёзки.
    key: (String, String),
    /// Владелец форм и модулей.
    owner_key: String,
    area: String,
}

fn stored_externals(conn: &Connection) -> rusqlite::Result<Vec<Stored>> {
    conn.prepare_cached(
        "SELECT full_name, meta_type, name, sub_config FROM metadata_objects WHERE repo = ?1 \
         AND meta_type IN ('ExternalDataProcessor', 'ExternalReport')",
    )?
    .query_map([REPO_DEFAULT], |r| {
        let (kind, name, area): (String, String, String) = (r.get(1)?, r.get(2)?, r.get(3)?);
        let folder: String = area.nfc().collect();
        let plain = name.strip_suffix(&format!(" ({folder})")).unwrap_or(&name);
        Ok(Stored {
            full_name: r.get(0)?,
            key: (kind.clone(), name_key(plain)),
            owner_key: format!("{kind}s.{name}"),
            area,
        })
    })?
    .collect()
}

/// Пересобрать обработки папок `areas` вместе с папками их тёзок: имена тёзок
/// зависят друг от друга. Остальных обработок правка не касается.
pub(crate) fn refresh_externals(
    repo_root: &Path,
    conn: &Connection,
    mut areas: BTreeSet<String>,
) -> Result<ExternalsChange> {
    let stored = stored_externals(conn)?;
    let (scan, externals) = loop {
        let mut dirs: Vec<PathBuf> = Vec::new();
        // По возрастанию папка идёт раньше вложенных в неё.
        for dir in areas.iter().map(|area| repo_root.join(area)) {
            if dir.is_dir() && !dirs.iter().any(|known| dir.starts_with(known)) {
                dirs.push(dir);
            }
        }
        let scan = RepoScan::build_in(repo_root, &dirs);
        let externals = discover(&scan, Some(&areas));
        let mut names: HashSet<(String, String)> = externals
            .iter()
            .map(|item| (item.kind.to_owned(), item.key.clone()))
            .collect();
        let inside = stored.iter().filter(|old| areas.contains(&old.area));
        names.extend(inside.map(|old| old.key.clone()));
        let known = areas.len();
        let twins = stored.iter().filter(|old| names.contains(&old.key));
        areas.extend(twins.map(|old| old.area.clone()));
        if areas.len() == known {
            break (scan, externals);
        }
    };
    let old: Vec<&Stored> = stored
        .iter()
        .filter(|item| areas.contains(&item.area))
        .collect();
    let mut owners: HashSet<String> = old.iter().map(|item| item.owner_key.clone()).collect();
    owners.extend(externals.iter().map(External::owner_key));
    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    let mut forms = stored_forms(conn)?;
    let modules_before = stored_modules(conn)?;
    conn.execute("BEGIN", [])?;
    for item in &old {
        for (table, column, name) in [
            ("metadata_objects", "full_name", &item.full_name),
            ("data_links", "from_object", &item.full_name),
            ("dcs_schemas", "owner_full_name", &item.full_name),
            ("dcs_datasets", "template_full_name", &item.full_name),
            ("metadata_forms", "owner_full_name", &item.owner_key),
            ("metadata_modules", "object_name", &item.owner_key),
        ] {
            // Само имя и всё под ним: за точкой в порядке знаков сразу идёт `/`.
            for condition in ["= ?2", ">= ?2 || '.' AND {} < ?2 || '/'"] {
                let condition = condition.replace("{}", column);
                conn.prepare_cached(&format!(
                    "DELETE FROM {table} WHERE repo = ?1 AND {column} {condition}"
                ))?
                .execute(params![REPO_DEFAULT, name])?;
            }
        }
    }
    migrate_metadata_modules_key(conn)?;
    for target in &insert_externals(&scan, conn, &externals)? {
        rebuild_dcs_schema(conn, target)?;
    }
    conn.execute("COMMIT", [])?;
    forms.extend(stored_forms(conn)?);
    forms.retain(|(owner, _)| owners.contains(owner));
    let mut change = ExternalsChange {
        forms,
        ..Default::default()
    };
    let modules_now = stored_modules(conn)?;
    for (path, name, _) in modules_before.difference(&modules_now) {
        change.modules.insert(path.clone());
        change.module_names.insert(name.clone());
    }
    for (path, _, _) in modules_now.difference(&modules_before) {
        change.modules.insert(path.clone());
    }
    Ok(change)
}

/// Записать обработки, прежние строки которых уже удалены. Возвращает их схемы
/// компоновки.
fn insert_externals(
    scan: &RepoScan,
    conn: &Connection,
    externals: &[External],
) -> Result<Vec<DcsTarget>> {
    let repo_root = &scan.repo_root;
    // Модули раскладываются по обработкам один раз: в выгрузке десятки тысяч файлов.
    let mut modules: HashMap<&Path, Vec<&PathBuf>> = externals
        .iter()
        .map(|item| (item.dir.as_path(), Vec::new()))
        .collect();
    for path in &scan.bsl_files {
        for dir in path.ancestors().skip(1) {
            if let Some(list) = modules.get_mut(dir) {
                list.push(path);
            }
        }
    }
    let mut schemas = Vec::new();
    for item in externals {
        insert_object(repo_root, conn, item)?;
        for row in template_rows(repo_root, item) {
            let (inserted, _) = insert_template_row(conn, &row)?;
            if let (true, Some(rel)) = (inserted > 0, row.schema_content()) {
                schemas.push(DcsTarget {
                    content_abs: repo_root.join(rel),
                    content_rel: rel.to_string(),
                    template_full_name: row.full_name.clone(),
                    owner_full_name: row.owner_full_name.clone(),
                });
            }
        }
        insert_modules(repo_root, conn, item, &modules[item.dir.as_path()])?;
    }
    insert_forms(scan, conn, externals)?;
    backfill_data_link_keys(conn)?;
    crate::schema::backfill_metadata_object_keys(conn)?;
    Ok(schemas)
}

/// Форма внешней обработки, которой принадлежит модуль: `(владелец, имя)` как в
/// `metadata_forms`. По пути её не узнать: имя берётся из описания.
pub(crate) fn external_form_of_module(
    conn: &Connection,
    code_path: &str,
) -> rusqlite::Result<Option<(String, String)>> {
    let object: Option<String> = conn
        .prepare_cached(
            "SELECT object_name FROM metadata_modules WHERE repo = ?1 AND code_path = ?2 \
             AND (object_name GLOB 'ExternalReports.*' \
                  OR object_name GLOB 'ExternalDataProcessors.*')",
        )?
        .query_row(params![REPO_DEFAULT, code_path], |r| r.get(0))
        .optional()?;
    Ok(object.and_then(|object| {
        let (owner, form) = object.rsplit_once(".Form.")?;
        Some((owner.to_owned(), form.to_owned()))
    }))
}

fn insert_object(repo_root: &Path, conn: &Connection, item: &External) -> Result<()> {
    let full_name = item.full_name();
    let structure = match parse_object_structure_content(&item.descriptor, &item.content) {
        Ok(structure) => (!structure.is_empty()).then(|| structure.to_json().to_string()),
        Err(e) => {
            tracing::warn!("внешняя обработка {}: {}", item.descriptor.display(), e);
            None
        }
    };
    conn.prepare_cached(
        "INSERT OR IGNORE INTO metadata_objects \
         (repo, full_name, meta_type, name, synonym, attributes_json, synonyms_json, sub_config) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .execute(params![
        REPO_DEFAULT,
        full_name,
        item.kind,
        item.name,
        item.synonym,
        structure,
        synonyms_json(&item.synonyms),
        rel_path(repo_root, &item.area),
    ])?;
    let edges: Vec<DataLinkEdge> = match parse_object_attributes_xml(&item.content) {
        Ok(edges) => edges,
        Err(e) => {
            tracing::warn!("внешняя обработка {}: {}", item.descriptor.display(), e);
            Vec::new()
        }
    };
    let mut insert = conn.prepare_cached(
        "INSERT OR IGNORE INTO data_links \
         (repo, from_object, from_path, to_object, link_kind, is_composite, is_universal) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for edge in edges {
        insert.execute(params![
            REPO_DEFAULT,
            full_name,
            edge.from_path,
            edge.to_object.nfc().collect::<String>(),
            edge.link_kind,
            edge.is_composite as i64,
            edge.is_universal as i64,
        ])?;
    }
    Ok(())
}

fn template_rows(repo_root: &Path, item: &External) -> Vec<TemplateRow> {
    let Ok(entries) = std::fs::read_dir(item.dir.join("Templates")) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "xml") && path.is_file())
        .collect();
    paths.sort();
    let owner = item.full_name();
    paths
        .iter()
        .filter_map(|path| template_row_of_owner(repo_root, path, owner.clone()))
        .collect()
}

/// Модули объекта. `extension_name` — папка обработки, как у областей расширений.
fn insert_modules(
    repo_root: &Path,
    conn: &Connection,
    item: &External,
    modules: &[&PathBuf],
) -> Result<()> {
    let area = rel_path(repo_root, &item.area);
    let insert = |path: &Path, object: String, kind: &'static str, id: Option<String>| {
        let (Some(property_id), Some(object_id)) = (property_id_by_type(kind), id) else {
            return Ok(());
        };
        insert_module_row(
            conn,
            &ModuleRow::external(
                rel_path(repo_root, path),
                object,
                kind,
                object_id,
                property_id,
                &area,
            ),
        )
    };
    if let Some(module) = &item.module {
        let id = extract_object_uuid_from_str(&item.content);
        insert(module, item.owner_key(), "ObjectModule", id)?;
    }
    for path in modules {
        let Some((object, kind, id)) = module_owner(item, path) else {
            continue;
        };
        insert(path, object, kind, id)?;
    }
    Ok(())
}

/// Владелец, вид и идентификатор модуля внутри каталога объекта.
fn module_owner(item: &External, path: &Path) -> Option<(String, &'static str, Option<String>)> {
    let raw = module_type_by_filename(path.file_name()?.to_str()?)?;
    let (kind, _) = modules::classify_module(path, raw);
    let parts: Vec<&str> = path
        .strip_prefix(&item.dir)
        .ok()?
        .components()
        .filter_map(|part| part.as_os_str().to_str())
        .collect();
    let named = |label: &str, name: &str| {
        let name: String = name.nfc().collect();
        format!("{}.{label}.{name}", item.owner_key())
    };
    Some(match parts.as_slice() {
        ["Forms", form, _, ..] => {
            let descriptor = item.dir.join("Forms").join(format!("{form}.xml"));
            let id = extract_form_uuid_any_from_file(&descriptor).ok().flatten();
            (named("Form", form), kind, id)
        }
        ["Commands", command, _, ..] => (
            named("Command", command),
            kind,
            extract_command_uuid_from_str(&item.content, command),
        ),
        _ => (
            item.owner_key(),
            kind,
            extract_object_uuid_from_str(&item.content),
        ),
    })
}

fn insert_forms(scan: &RepoScan, conn: &Connection, externals: &[External]) -> Result<()> {
    use rayon::prelude::*;
    let owners: HashMap<&Path, &External> = externals
        .iter()
        .map(|item| (item.dir.as_path(), item))
        .collect();
    let entries: Vec<_> = scan
        .form_xmls
        .par_iter()
        .filter_map(|path| {
            // `<объект>/Forms/<Форма>/[Ext/]Form.xml`
            let mut form = path.parent()?;
            if form.file_name()?.to_str()? == "Ext" {
                form = form.parent()?;
            }
            let container = form.parent()?;
            if container.file_name()?.to_str()? != "Forms" {
                return None;
            }
            let owner = owners.get(container.parent()?)?;
            let name: String = form.file_name()?.to_str()?.nfc().collect();
            Some((
                (owner.owner_key(), name),
                (rel_path(&scan.repo_root, path), parse_form_file(path)),
            ))
        })
        .collect();
    let mut forms = BTreeMap::<_, Vec<_>>::new();
    for (key, source) in entries {
        forms.entry(key).or_default().push(source);
    }
    let mut stmt = conn.prepare(INSERT_XML_FORM)?;
    for ((owner, form), sources) in forms {
        insert_xml_form(&mut stmt, &owner, &form, sources)?;
    }
    Ok(())
}

/// Папки внешних обработок, которых коснулась пачка: по диску и, для удалённых
/// файлов, по перечню. Тексты модулей слой не читает: важно только их появление и
/// исчезновение.
pub(crate) fn externals_touched(
    repo_root: &Path,
    conn: &Connection,
    changed: &[PathBuf],
    deleted: &[PathBuf],
) -> Result<BTreeSet<String>> {
    let known: Vec<String> = conn
        .prepare_cached(
            "SELECT DISTINCT sub_config FROM metadata_objects WHERE repo = ?1 \
             AND meta_type IN ('ExternalDataProcessor', 'ExternalReport')",
        )?
        .query_map([REPO_DEFAULT], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    // Каталоги без внешних обработок: вместе с проверенными выше по пути.
    let mut plain: HashSet<PathBuf> = HashSet::new();
    let mut area_on_disk = |path: &Path| {
        let mut passed = Vec::new();
        for dir in path.ancestors().skip(1) {
            if !dir.starts_with(repo_root) || plain.contains(dir) {
                break;
            }
            if is_unpacked_area(dir) {
                return Some(rel_path(repo_root, dir));
            }
            let parent = dir.parent().unwrap_or(repo_root);
            // Объект разобранной обработки лежит в её папке: до неё ещё дойдём.
            let nested = parent.ends_with("DataProcessors") || parent.ends_with("Reports");
            if !nested && is_external_object_dir(dir) {
                return Some(rel_path(repo_root, parent));
            }
            passed.push(dir.to_path_buf());
        }
        plain.extend(passed);
        None
    };
    let parent_area = |path: &Path| path.parent().map(|dir| rel_path(repo_root, dir));
    let mut areas = BTreeSet::new();
    for path in deleted.iter().chain(changed) {
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if is_marker_file(name) {
            areas.extend(parent_area(path));
            continue;
        }
        if !is_layer_input(path) {
            continue;
        }
        let rel = rel_path(repo_root, path);
        let is_code = is_bsl_module(path);
        // `….obj.bsl` бывает только у разобранной обработки.
        if is_code && name.ends_with(".obj.bsl") {
            if name == UNPACKED_MODULE && path.is_file() != has_module(conn, &rel)? {
                areas.extend(parent_area(path));
            }
            continue;
        }
        if is_code && path.is_file() && has_module(conn, &rel)? {
            continue;
        }
        let listed = |area: &String| area.is_empty() || rel.starts_with(&format!("{area}/"));
        areas.extend(known.iter().filter(|area| listed(area)).cloned());
        if !is_code && external_root(path).is_some() {
            areas.extend(parent_area(path));
        }
        areas.extend(area_on_disk(path));
    }
    Ok(areas)
}

/// Есть ли у файла строка модуля внешней обработки. Её ведёт этот слой, и
/// пофайловая ветка модулей такую строку не трогает.
pub(crate) fn has_module(conn: &Connection, code_path: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT 1 FROM metadata_modules WHERE repo = ?1 AND code_path = ?2 \
         AND (object_name GLOB 'ExternalReports.*' OR object_name GLOB 'ExternalDataProcessors.*')",
    )?
    .exists(params![REPO_DEFAULT, code_path])
}
