//! Инкрементальное обновление по событиям наблюдателя: пофайловые ветки
//! и сверка состава области по описи выгрузки.

use crate::code_usages::extract_code_usages_for_index;
use crate::xml::config_dump_info::parse_config_dump_info_rows;
use crate::xml::event_subscriptions::parse_event_subscription_file;
use crate::xml::forms::parse_form_file;
use crate::xml::object_attributes::{
    parse_object_attributes_file, parse_object_header_xml_labels, synonyms_json,
};
use anyhow::Result;
use code_index_core::storage::Storage;
use rusqlite::{params, OptionalExtension};
use std::collections::HashSet;
use std::path::Path;
use unicode_normalization::UnicodeNormalization;

use super::*;

/// Per-object обновление `data_links` для одного объекта: удалить его прежние
/// рёбра (`from_object = X`) и переразобрать только его XML. Покрывает и
/// recorder-рёбра (движения документа), т.к. они тоже имеют `from_object`
/// = документ. Если файл удалён — рёбра просто исчезают.
///
/// Состав плана обмена (`Ext/Content.xml`) и запросы схем компоновки
/// (`Templates/…`) описаны не здесь, а в своих файлах. Их рёбра не трогаем:
/// вернуть их отсюда нечем, а при правке этих файлов их обновляют свои ветки.
pub(crate) fn update_data_links_for_object(
    conn: &rusqlite::Connection,
    roots: &[std::path::PathBuf],
    xml_path: &Path,
) -> Result<()> {
    let owner_full = match object_full_name_from_path(xml_path) {
        Some((_mt, full)) => full,
        None => return Ok(()),
    };
    // Папка (plural) и имя объекта — из пути; ищем копии объекта во ВСЕХ sub-config
    // и объединяем рёбра (симметрично bulk index_data_links), а не разбираем один
    // пришедший файл. Удалённая/ушедшая копия отсеивается сама (файла нет).
    let folder = match xml_path
        .parent()
        .and_then(|d| d.file_name())
        .and_then(|s| s.to_str())
    {
        Some(s) => s.to_string(),
        None => return Ok(()),
    };
    let stem = match xml_path.file_stem().and_then(|s| s.to_str()) {
        Some(s) => s.to_string(),
        None => return Ok(()),
    };
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM data_links WHERE repo = ? AND from_object = ? \
         AND link_kind NOT IN ('subsystem_content', 'exchange_plan_content', \
          'defined_type_content', 'functional_option_location', \
          'functional_option_content', 'dcs_query')",
        params![REPO_DEFAULT, &owner_full],
    )?;
    {
        let mut stmt = conn.prepare(
            "INSERT OR IGNORE INTO data_links \
             (repo, from_object, from_path, to_object, link_kind, is_composite, is_universal) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )?;
        for root in roots {
            let Some(cand) = equivalent_path(&root.join(&folder).join(format!("{}.xml", stem)))
            else {
                continue;
            };
            if !cand.is_file() {
                continue;
            }
            match parse_object_attributes_file(&cand, &owner_full) {
                Ok(edges) => {
                    for edge in edges {
                        stmt.execute(params![
                            REPO_DEFAULT,
                            &owner_full,
                            &edge.from_path,
                            edge.to_object.nfc().collect::<String>(),
                            edge.link_kind,
                            edge.is_composite as i64,
                            edge.is_universal as i64,
                        ])?;
                    }
                }
                Err(e) => {
                    tracing::warn!("update_data_links_for_object {}: {}", cand.display(), e)
                }
            }
        }
    }
    backfill_data_link_keys(conn)?;
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Per-object обновление `metadata_objects.attributes_json` для одного объекта.
/// Переразбирает структуру по ВСЕМ sub-config'ам этого объекта (base + копии в
/// расширениях) и пишет СЛИТУЮ структуру (или NULL, если ни в одной sub-config
/// нет непустой структуры). Мердж нужен, чтобы правка XML объекта в одном
/// расширении не затирала базовые реквизиты (см. `ObjectStructure::merge_from`);
/// без него инкремент расходился бы с полным пересбором. Строка объекта должна
/// уже существовать (создаётся `index_metadata_objects`).
pub(crate) fn update_object_attributes_for_object(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[std::path::PathBuf],
    xml_path: &Path,
) -> Result<()> {
    let owner_full = match object_full_name_from_path(xml_path) {
        Some((_mt, full)) => full,
        None => return Ok(()),
    };
    // Папка (plural) и имя объекта — из пути изменённого XML; ищем копии этого
    // объекта во всех sub-config (`roots`, посчитаны один раз на пачку) и мерджим
    // (base-first).
    let folder = match xml_path
        .parent()
        .and_then(|d| d.file_name())
        .and_then(|s| s.to_str())
    {
        Some(s) => s.to_string(),
        None => return Ok(()),
    };
    let stem = match xml_path.file_stem().and_then(|s| s.to_str()) {
        Some(s) => s.to_string(),
        None => return Ok(()),
    };
    let (structure, issues) = merged_object_structure(roots, &folder, &stem);
    let json_opt = structure.map(|s| s.to_json().to_string());
    conn.execute(
        "UPDATE metadata_objects SET attributes_json = ? WHERE repo = ? AND full_name = ?",
        params![json_opt, REPO_DEFAULT, &owner_full],
    )?;
    // Признаки неполного разбора копий объекта (#138): исправленная копия
    // признак теряет, сломанная — получает.
    clear_parse_issues(conn, ISSUE_OBJECT, Some(&owner_full))?;
    for (path, reason) in issues {
        let source = rel_path(repo_root, &path);
        set_parse_issue(conn, &source, ISSUE_OBJECT, &owner_full, Some(&reason))?;
    }
    Ok(())
}

/// Per-object upsert строки `metadata_objects` (перечень + синоним + владелец
/// `sub_config`) из шапки объектного XML. В отличие от `index_metadata_objects`
/// (полный DELETE repo + reinsert из Configuration.xml на триггере
/// `config_changed`), ведёт ОДИН объект точечно на объектном событии — закрывает
/// дыру «синоним/перечень изменённого объекта не обновляются, если в батче нет
/// Configuration.xml».
///
/// Синоним и владелец вычисляются ПЕРЕСБОРОМ по всем sub-config'ам объекта
/// (base-first), а не по одному пришедшему файлу — результат детерминирован при
/// любом порядке прихода событий (как в `update_object_attributes_for_object`).
/// `attributes_json` НЕ трогаем: его отдельно ведёт
/// `update_object_attributes_for_object`, `ON CONFLICT` его сохраняет.
///
/// Владелец ([`is_own_extension_object`]): копия в base ИЛИ `Adopted` → база
/// (`''`); собственный объект расширения → путь расширения. Строку из воздуха не
/// создаём — если на диске нет ни одной копии (объект удалён), выходим (удаление
/// ведёт отдельная ветка Фазы 2).
pub(crate) fn upsert_metadata_object(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[std::path::PathBuf],
    xml_path: &Path,
) -> Result<()> {
    let (meta_type, mut full_name) = match object_full_name_any(xml_path) {
        Some(x) => x,
        None => return Ok(()),
    };
    let stem = match xml_path.file_stem().and_then(|s| s.to_str()) {
        Some(s) => s.to_string(),
        None => return Ok(()),
    };
    // Путь копии внутри области. У подсистемы он берётся целиком от папки
    // `Subsystems`, а имя — цепочкой родителей (#120): вложенная лежит глубже
    // и по листовому имени совпала бы с тёзкой из другого раздела.
    let rel_in_root: std::path::PathBuf = if meta_type == "Subsystem" {
        let Some(dir) = subsystems_dir_of(roots, xml_path) else {
            return Ok(());
        };
        let Some(chain) = subsystem_full_name(&dir, xml_path) else {
            return Ok(());
        };
        full_name = chain;
        match xml_path.strip_prefix(dir.parent().unwrap_or(&dir)) {
            Ok(rel) => rel.to_path_buf(),
            Err(_) => return Ok(()),
        }
    } else {
        match xml_path
            .parent()
            .and_then(|d| d.file_name())
            .and_then(|s| s.to_str())
        {
            Some(folder) => Path::new(folder).join(format!("{}.xml", stem)),
            None => return Ok(()),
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
        let content = match crate::xml::read_text(&cand) {
            Ok(c) => c,
            Err(_) => continue,
        };
        any_copy = true;
        // Синоним base-first: первый непустой (roots идут base-first).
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

    if !any_copy {
        return Ok(());
    }

    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    conn.execute("BEGIN", [])?;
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
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Per-file обновление строки `metadata_forms` для одной формы по её Form.xml.
/// Слой `form_event` графа пересобирается отдельно (после всех форм батча).
pub(crate) fn update_metadata_forms_for_file(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[std::path::PathBuf],
    form_xml_path: &Path,
) -> Result<()> {
    let (owner_full, form_name) = match decode_form_path(repo_root, form_xml_path) {
        Some(t) => t,
        None => return Ok(()),
    };
    let mut paths = std::collections::BTreeSet::from([form_xml_path.to_path_buf()]);
    let stored = conn
        .query_row(
            "SELECT source_paths_json, parse_errors_json FROM metadata_forms \
             WHERE repo = ? AND owner_full_name = ? AND form_name = ?",
            params![REPO_DEFAULT, &owner_full, &form_name],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    let mut known = Vec::<String>::new();
    if let Some((source_paths, errors)) = stored {
        known = serde_json::from_str(&source_paths)?;
        if let Some(errors) = errors {
            known.extend(
                serde_json::from_str::<Vec<FormXmlError>>(&errors)?
                    .into_iter()
                    .map(|error| error.path),
            );
        }
    }
    if let Some((folder, object)) = owner_full.split_once('.').filter(|_| known.is_empty()) {
        for root in roots {
            let object = root.join(folder).join(object);
            let dir = if folder == "CommonForms" {
                object
            } else {
                object.join("Forms").join(&form_name)
            };
            for candidate in [dir.join("Form.xml"), dir.join("Ext/Form.xml")] {
                if let Some(path) = equivalent_path(&candidate) {
                    if decode_form_path(repo_root, &path)
                        .is_some_and(|key| key.0 == owner_full && key.1 == form_name)
                    {
                        paths.insert(path);
                    }
                }
            }
        }
    }
    paths.extend(known.into_iter().filter_map(|path| {
        let candidate = Path::new(&path);
        candidate
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
            .then(|| repo_root.join(candidate))
    }));
    let sources: Vec<_> = paths
        .into_iter()
        .filter(|path| path.is_file())
        .map(|path| (rel_path(repo_root, &path), parse_form_file(&path)))
        .collect();
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM metadata_forms WHERE repo = ? AND owner_full_name = ? AND form_name = ?",
        params![REPO_DEFAULT, &owner_full, &form_name],
    )?;
    if !sources.is_empty() {
        let mut stmt = tx.prepare(INSERT_XML_FORM)?;
        insert_xml_form(&mut stmt, &owner_full, &form_name, sources)?;
    }
    tx.commit()?;
    Ok(())
}

/// Per-file обновление паспорта макета объекта по его описанию. Файл удалён —
/// строка просто уходит из перечня.
///
/// Имя макета берётся из пути (`Templates/<Имя>.xml`), а не только из шапки:
/// у удалённого файла шапку прочитать уже нельзя, а снести его строку нужно.
pub(crate) fn update_object_template_for_file(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    template_xml_path: &Path,
) -> Result<()> {
    let Some(owner) = template_owner_from_path(template_xml_path) else {
        return Ok(());
    };
    let Some(stem) = template_xml_path.file_stem().and_then(|s| s.to_str()) else {
        return Ok(());
    };
    let full_name = format!("{}.Template.{}", owner, stem.nfc().collect::<String>());
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM metadata_objects WHERE repo = ? AND meta_type = 'Template' AND full_name = ?",
        params![REPO_DEFAULT, &full_name],
    )?;
    // Строки схемы компоновки и её рёбра уходят вместе с паспортом макета.
    delete_dcs_for_template(conn, &full_name)?;
    if template_xml_path.is_file() {
        if let Some(row) = template_row_from_path(repo_root, template_xml_path) {
            // Имя в шапке может отличаться от имени файла (переименование
            // мимо выгрузки) — тогда строка заводится под именем из шапки,
            // а прежняя уже снесена выше.
            if row.full_name != full_name {
                conn.execute(
                    "DELETE FROM metadata_objects \
                     WHERE repo = ? AND meta_type = 'Template' AND full_name = ?",
                    params![REPO_DEFAULT, &row.full_name],
                )?;
                delete_dcs_for_template(conn, &row.full_name)?;
            }
            insert_template_row(conn, &row)?;
            // Строка заведена заново: если это схема компоновки с
            // существующим файлом содержимого — пересобираем её `dcs_*`.
            rebuild_dcs_for_config_descriptor(repo_root, conn, template_xml_path, &row.full_name)?;
        }
    }
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Пересобрать `dcs_*` макета формата Конфигуратора по файлу его СОДЕРЖИМОГО
/// (`<…>/Templates/<Имя>/Ext/Template.<ext>`). Имя макета — папка-прародитель
/// (`<Имя>`), владелец — из восстановленного пути описания
/// `<…>/Templates/<Имя>.xml`.
fn update_dcs_for_config_template(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    path: &Path,
) -> Result<()> {
    let Some(template_dir) = path.parent().and_then(|d| d.parent()) else {
        return Ok(());
    };
    let Some(name) = template_dir.file_name().and_then(|s| s.to_str()) else {
        return Ok(());
    };
    let Some(templates_dir) = template_dir.parent() else {
        return Ok(());
    };
    // Общие макеты лежат прямо в `CommonTemplates/<Имя>/Ext` — папки
    // `Templates` у них нет, и `template_owner_from_path` тут ничего не разберёт
    // (объекта-владельца у общего макета не существует).
    let owner = match templates_dir.file_name().and_then(|s| s.to_str()) {
        Some("CommonTemplates") => format!("CommonTemplate.{}", name),
        _ => {
            let descriptor = templates_dir.join(format!("{}.xml", name));
            match template_owner_from_path(&descriptor) {
                Some(o) => o,
                None => return Ok(()),
            }
        }
    };
    let template_full = if owner.starts_with("CommonTemplate.") {
        owner.clone()
    } else {
        format!("{}.Template.{}", owner, name)
    };
    update_dcs_content(
        conn,
        &DcsTarget {
            template_full_name: template_full,
            owner_full_name: owner,
            content_rel: rel_path(repo_root, path),
            content_abs: path.to_path_buf(),
        },
    )
}

/// Per-file обновление строки `event_subscriptions` по её XML. Слой
/// `subscription` графа пересобирается отдельно (после всех подписок батча).
pub(crate) fn update_event_subscription_for_file(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    xml_path: &Path,
) -> Result<()> {
    let in_dir = xml_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        == Some("EventSubscriptions");
    if !in_dir || xml_path.extension().and_then(|e| e.to_str()) != Some("xml") {
        return Ok(());
    }
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute("DELETE FROM event_subscriptions WHERE repo=?1 AND (source_path=?2 OR (owner=?3 AND name=?4))",
        params![REPO_DEFAULT,rel_path(repo_root,xml_path),subscription_owner(repo_root,xml_path),xml_path.file_stem().and_then(|s| s.to_str()).unwrap_or("")])?;
    if xml_path.is_file() {
        match parse_event_subscription_file(xml_path) {
            Ok(Some(sub)) => {
                insert_event_subscription(repo_root, conn, xml_path, &sub)?;
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(
                "update_event_subscription_for_file {}: {}",
                xml_path.display(),
                e
            ),
        }
    }
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Файл СОДЕРЖИМОГО макета формата Конфигуратора по его пути:
/// `<…>/Templates/<Имя>/Ext/Template.<ext>` — стем `Template`, родительская
/// папка `Ext`, а её прародитель лежит в `Templates`. Расширение не проверяем:
/// у схемы компоновки это `.xml`, у табличного документа `.mxl`, и вид макета
/// из раскладки не виден.
fn is_config_template_content(path: &Path) -> bool {
    if path.file_stem().and_then(|s| s.to_str()) != Some("Template") {
        return false;
    }
    let Some(ext_dir) = path.parent() else {
        return false;
    };
    if ext_dir.file_name().and_then(|s| s.to_str()) != Some("Ext") {
        return false;
    }
    ext_dir
        .parent()
        .and_then(|d| d.parent())
        .and_then(|d| d.file_name())
        .and_then(|s| s.to_str())
        == Some("Templates")
}

/// Обновить справочник экспорта и пересчитать рёбра файлов пакета и зависящих
/// от них процедур. Сброс возвращает и рёбра, отброшенные прежним отсевом.
/// `modules_before` — имена модулей пакета до обновления перечня: по ним находятся
/// модули расширений, у которых в этом пакете исчез модуль основы.
fn refresh_batch_call_graph(
    conn: &rusqlite::Connection,
    batch: &[String],
    mut modules_before: HashSet<String>,
) -> Result<()> {
    let t = std::time::Instant::now();
    let _ = conn.execute("ROLLBACK", []);
    let tx = conn.unchecked_transaction()?;
    let mut affected = std::collections::HashSet::new();
    let mut unchanged_managers = std::collections::HashSet::new();
    for path in batch {
        let (changed, unchanged_manager) = update_exported_procs_for_file(&tx, path)?;
        affected.extend(changed);
        if unchanged_manager {
            unchanged_managers.insert(path.as_str());
        }
    }
    if exported_procs_empty(&tx) {
        tracing::info!("справочник экспортных процедур пуст — собираю целиком");
        rebuild_exported_procs(&tx)?;
    }
    code_index_core::logging::stage_add("справочник экспортных", t.elapsed());

    let t = std::time::Instant::now();
    create_batch_scope(&tx, batch)?;
    let mut dependents = module_variable_dependents(&tx, batch, &unchanged_managers)?;
    modules_before.extend(module_names(&tx, batch)?);
    dependents.extend(base_module_dependents(&tx, batch, &modules_before)?);
    if !affected.is_empty() {
        // Индекс calls(callee) находит и вызовы, отброшенные из графа ранее.
        let mut callers = tx.prepare(
            "SELECT f.path, c.caller FROM calls c JOIN files f ON f.id = c.file_id \
             WHERE c.callee = ?1 AND c.caller IS NOT NULL \
               AND NOT EXISTS (SELECT 1 FROM tmp_pcg_keys k \
                               WHERE k.key = f.path || '::' || c.caller)",
        )?;
        let variants = common_module_spellings(&tx, &affected)?;
        for callee in affected.iter().chain(&variants) {
            let rows = callers.query_map([callee], |r| Ok((r.get(0)?, r.get(1)?)))?;
            dependents.extend(rows.collect::<rusqlite::Result<Vec<_>>>()?);
        }
    }
    dependents.sort_unstable();
    dependents.dedup();
    let found = t.elapsed();
    reset_direct_edges_of_callers(&tx, &dependents)?;
    extend_batch_scope(&tx, &dependents)?;
    tracing::debug!(
        "зависимых процедур {} — поиск {} мс, рёбра {} мс",
        dependents.len(),
        found.as_millis(),
        (t.elapsed() - found).as_millis()
    );
    resolve_and_prune_direct_edges(&tx, EdgeScope::Batch, "proc_call_graph")?;
    drop_batch_scope(&tx)?;
    tx.commit()?;
    Ok(())
}

/// Имена модулей (`metadata_modules.full_name`) по путям `.bsl`.
fn module_names(conn: &rusqlite::Connection, paths: &[String]) -> Result<HashSet<String>> {
    let mut stmt =
        conn.prepare("SELECT full_name FROM metadata_modules WHERE repo = ?1 AND code_path = ?2")?;
    let mut names = HashSet::new();
    for path in paths {
        let rows = stmt.query_map(params![REPO_DEFAULT, path], |r| r.get(0))?;
        names.extend(rows.collect::<rusqlite::Result<Vec<String>>>()?);
    }
    Ok(names)
}

/// Процедуры модулей расширений вне пакета, которые зовут что-то по имени без
/// точки: адрес такого вызова зависит от модуля основы (правило (а2)), а он мог
/// измениться, появиться или исчезнуть. `modules` — имена модулей пакета.
fn base_module_dependents(
    conn: &rusqlite::Connection,
    batch: &[String],
    modules: &HashSet<String>,
) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT d.source_file, d.caller FROM metadata_modules m
         CROSS JOIN direct_edge_files d ON d.repo = m.repo AND d.source_file = m.code_path
         WHERE m.repo = ?1 AND m.full_name = ?2 AND m.extension_name > ''
           AND instr(d.callee, '.') = 0",
    )?;
    let mut out = Vec::new();
    for name in modules {
        let rows = stmt.query_map(params![REPO_DEFAULT, name], |r| Ok((r.get(0)?, r.get(1)?)))?;
        out.extend(rows.collect::<rusqlite::Result<Vec<(String, String)>>>()?);
    }
    let batch: HashSet<&str> = batch.iter().map(String::as_str).collect();
    out.retain(|(file, _)| !batch.contains(file.as_str()));
    Ok(out)
}

fn common_module_spellings(
    conn: &rusqlite::Connection,
    affected: &std::collections::HashSet<String>,
) -> Result<std::collections::HashSet<String>> {
    let mut modules = std::collections::HashMap::<_, std::collections::HashSet<&str>>::new();
    for callee in affected {
        if let Some((module, method)) = callee
            .split_once('.')
            .filter(|(_, method)| !method.contains('.'))
        {
            modules
                .entry(module.to_lowercase())
                .or_default()
                .insert(method);
        }
    }

    // The covering callee index yields each spelling once. Match all changed
    // methods of a module before fetching the actual calls.
    let mut spellings = conn
        .prepare_cached("SELECT DISTINCT callee FROM calls WHERE callee >= ?1 AND callee < ?2")?;
    let mut variants = std::collections::HashSet::new();
    for (module, methods) in modules {
        for prefix in common_module_prefixes(&module) {
            let upper = format!("{prefix}\u{10ffff}");
            let mut rows = spellings.query(params![&prefix, &upper])?;
            while let Some(row) = rows.next()? {
                let raw: String = row.get(0)?;
                if raw.split_once('.').is_some_and(|(owner, method)| {
                    methods.contains(method) && owner.to_lowercase() == module
                }) && !affected.contains(&raw)
                {
                    variants.insert(raw);
                }
            }
        }
    }
    Ok(variants)
}

fn common_module_prefixes(owner: &str) -> std::collections::BTreeSet<String> {
    let mut prefixes = std::collections::BTreeSet::from([String::new()]);
    for ch in owner.chars().take(3) {
        let lower = ch.to_lowercase().collect::<String>();
        let upper = ch.to_uppercase().collect::<String>();
        prefixes = prefixes
            .into_iter()
            .flat_map(|prefix| [format!("{prefix}{lower}"), format!("{prefix}{upper}")])
            .collect();
    }
    if owner.chars().count() <= 3 {
        prefixes = prefixes
            .into_iter()
            .map(|prefix| format!("{prefix}."))
            .collect();
    }
    prefixes
}

/// Инкрементально обновить extras для файлов одного watcher-батча.
///
/// Маршрутизация по типу файла:
///   * `.bsl` → slice-rebuild слоя `direct` из `calls` (без чтения файлов);
///   * объектный XML (в `OBJECT_FOLDERS`) → per-object `data_links` +
///     структура (только этот объект);
///   * `Form.xml` → per-form строка + slice-rebuild слоя `form_event`;
///   * `EventSubscriptions/*.xml` → per-sub строка + slice-rebuild слоя
///     `subscription`.
///
/// Изменение `ConfigDumpInfo.xml` (опись выгрузки) = триггер сверки состава
/// объектов области (Фаза 3): `reconcile_area` точечно diff-ит реестр
/// `config_manifest` и удаляет из индекса ТОЛЬКО пропавшие объекты (каскад по
/// дому / пере-сборка заимствователя). Добавленные и изменённые объекты
/// индексируются своим ходом пофайловыми ветками — квадратичный полный пересбор
/// метаданного слоя на каждую область больше не нужен.
///
/// `ANALYZE` здесь не вызываем (в отличие от полного пути): статистика,
/// собранная при initial reindex, остаётся достаточной; ежебатчевый ANALYZE
/// (~0.6 с) убил бы выигрыш. Содержимое таблиц от ANALYZE не зависит, поэтому
/// эквивалентность full↔incremental не нарушается.
pub fn run_incremental_extras(
    repo_root: &Path,
    storage: &mut Storage,
    changed: &[std::path::PathBuf],
    deleted: &[std::path::PathBuf],
) -> Result<()> {
    // Выгрузка 1C:EDT — своя раскладка и свои имена файлов. Разбор путей ниже
    // рассчитан на формат Конфигуратора (расширение `xml`, объект прямо внутри
    // папки типа, имена `Rights.xml` / `Form.xml` / `ConfigDumpInfo.xml`), и для
    // EDT не срабатывала НИ ОДНА ветка: слой метаданных не обновлялся вовсе,
    // до полной переиндексации (E-4).
    let edt_srcs = super::edt_srcs_known(repo_root, storage.conn());
    if !edt_srcs.is_empty() {
        return run_edt_incremental(repo_root, &edt_srcs, storage, changed, deleted);
    }
    if deleted
        .iter()
        .any(|path| super::edt_forms::marker_root(path).is_some())
    {
        return super::run_index_extras(repo_root, storage);
    }
    let mut bsl_paths: Vec<&std::path::PathBuf> = Vec::new();
    let mut dump_info_areas: Vec<std::path::PathBuf> = Vec::new();
    let mut object_xmls: Vec<&std::path::PathBuf> = Vec::new();
    // Корневые объектные XML ВСЕХ типов верхнего уровня (надмножество object_xmls)
    // для точечного upsert перечня/синонима/владельца. Только changed (см. ниже).
    let mut all_object_xmls: Vec<&std::path::PathBuf> = Vec::new();
    let mut form_xmls: Vec<&std::path::PathBuf> = Vec::new();
    let mut sub_xmls: Vec<&std::path::PathBuf> = Vec::new();
    // Описания макетов объектов (`<Объект>/Templates/<Имя>.xml`).
    let mut template_xmls: Vec<&std::path::PathBuf> = Vec::new();
    // Файлы содержимого макетов (`<Объект>/Templates/<Имя>/Ext/Template.<ext>`):
    // для схемы компоновки по ним пересобираются `dcs_*`.
    let mut dcs_contents: Vec<&std::path::PathBuf> = Vec::new();
    // XML-выгрузка, годная как источник ссылок в коде (`CommonPicture.X`,
    // `style:X`): формы, схемы, стили, объектные XML. Обрабатывается тем же
    // пофайловым разбором, что и .bsl (`update_code_usages_for_file`), чтобы
    // правка формы обновляла и `metadata_code_usages`.
    let mut usage_xml_paths: Vec<&std::path::PathBuf> = Vec::new();
    // Источники data_links конфиг-уровня / role_rights изменились в этом батче.
    // Они лежат вне OBJECT_FOLDERS и не привязаны к одному объекту → при
    // попадании дешевле полностью пересобрать соответствующую таблицу.
    let mut refs_dirty = false;
    let mut roles_dirty = false;

    // changed + deleted объединяем: конкретное действие (reinsert vs delete)
    // функции решают по наличию файла на диске.
    for p in changed.iter().chain(deleted.iter()) {
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        let has_comp = |name: &str| p.components().any(|c| c.as_os_str().to_str() == Some(name));
        if fname == "Rights.xml" && has_comp("Roles") {
            roles_dirty = true;
        }
        if has_comp("Subsystems")
            || (fname == "Content.xml" && has_comp("ExchangePlans"))
            || has_comp("DefinedTypes")
            || has_comp("FunctionalOptions")
        {
            refs_dirty = true;
        }
        if ext.eq_ignore_ascii_case("bsl") {
            bsl_paths.push(p);
        } else if fname == "ConfigDumpInfo.xml" {
            // Опись выгрузки области — триггер сверки реестра config_manifest
            // (Фаза 3). Область = каталог описи (рядом с Configuration.xml).
            // Configuration.xml триггером БОЛЬШЕ не служит: источник истины о
            // составе объектов — опись, а не манифест. Дедуп областей батча.
            if let Some(area_root) = p.parent() {
                let ar = area_root.to_path_buf();
                if !dump_info_areas.contains(&ar) {
                    dump_info_areas.push(ar);
                }
            }
        } else if is_form_content_xml(p) {
            form_xmls.push(p);
        } else if ext == "xml"
            && p.parent()
                .and_then(|d| d.file_name())
                .and_then(|s| s.to_str())
                == Some("Templates")
        {
            // Описание макета объекта: паспорт в перечне обновляется точечно.
            template_xmls.push(p);
        } else if is_config_template_content(p) {
            // Содержимое макета объекта (`Templates/<Имя>/Ext/Template.<ext>`):
            // у схемы компоновки по нему пересобираются `dcs_*`.
            dcs_contents.push(p);
        } else if p
            .parent()
            .and_then(|d| d.file_name())
            .and_then(|s| s.to_str())
            == Some("EventSubscriptions")
            && ext == "xml"
        {
            sub_xmls.push(p);
        } else if object_full_name_from_path(p).is_some() {
            object_xmls.push(p);
        }
    }

    // XML-выгрузка как источник ссылок в коде (`CommonPicture.X`, `style:X`)
    // собирается НЕЗАВИСИМО от категории выше: один и тот же файл может быть и
    // `Form.xml` (для слоя форм), и носителем ссылок. `ConfigDumpInfo.xml`
    // (опись состава) исключён — там перечислены имена, а не ссылки.
    for p in changed.iter().chain(deleted.iter()) {
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext.eq_ignore_ascii_case("xml") && fname != "ConfigDumpInfo.xml" {
            usage_xml_paths.push(p);
        }
    }

    // Перечень + синоним + владелец точечно на объектных событиях (ВСЕ типы
    // верхнего уровня, а не только object_xmls со структурой): закрывает дыру,
    // когда в батче нет Configuration.xml. Только changed — существующие файлы;
    // удаление объектов ведёт отдельная ветка (Фаза 2), а upsert по несуществующим
    // копиям и так самозащищён (any_copy).
    for p in changed.iter().chain(deleted) {
        if object_full_name_any(p).is_some() {
            all_object_xmls.push(p);
        }
    }

    // Структурное изменение состава объектов (Configuration.xml в батче): мог
    // добавиться/удалиться/переименоваться объект. Пересобираем ТОЛЬКО лёгкий
    // XML-слой (перечень + структура + связи + права + формы + подписки + модули,
    // обход XML — секунды), а НЕ тяжёлый код-слой (термы ~260K / граф / usages).
    // Код-слой держат точечные update_*_for_file по .bsl этого батча (ниже),
    // поэтому здесь НЕ делаем return и НЕ зовём полный run_index_extras — это
    // убирает многоминутный re-enrichment на ходу (зависание daemon на bulk git).
    let conn = storage.conn();
    let bsl_batch: Vec<String> = bsl_paths.iter().map(|p| rel_path(repo_root, p)).collect();
    let modules_before = module_names(conn, &bsl_batch)?;
    // sub_config_roots (обход дерева repo) считаем ОДИН раз на пачку и прокидываем
    // в пофайловые функции — иначе каждая пере-сборка объекта делала бы свой обход
    // (до трёх на объект). Ленивое: только когда есть объектные/описные события,
    // иначе пачка «только .bsl» не платила бы за лишний обход дерева.
    let need_roots = !dump_info_areas.is_empty()
        || !all_object_xmls.is_empty()
        || !object_xmls.is_empty()
        || !form_xmls.is_empty();
    let roots: Vec<std::path::PathBuf> = if need_roots {
        sub_config_roots(repo_root)
    } else {
        Vec::new()
    };
    // Фаза 3: сверка затронутых областей по свежей описи вместо квадратичного
    // полного пересбора метаданного слоя. Каждая область → точечный diff реестра
    // config_manifest; индексные действия — ТОЛЬКО на удалении объектов (каскад
    // по дому / пере-сборка заимствователя). Добавление и изменение объектов
    // приезжает своим ходом через пофайловые ветки ниже (upsert_metadata_object
    // / update_*_for_*). reconcile_area ведёт собственные транзакции, поэтому
    // безопасен до пофайловых веток; home объекта читается ДО их правок.
    // Этапы называются так же, как при полной переиндексации: тот же слой —
    // то же имя, только объём работы другой. Время копится по имени, потому что
    // здесь слои обновляются пофайлово, а не одним проходом.
    let started = std::time::Instant::now();
    for area_root in &dump_info_areas {
        match reconcile_area(repo_root, conn, &roots, area_root) {
            Ok(s) => tracing::info!(
                "reconcile_area {}: +{} ~{} -{} (объектов удалено {}, пере-собрано {})",
                area_root.display(),
                s.added,
                s.updated,
                s.removed,
                s.deleted_objects,
                s.remerged_objects,
            ),
            Err(e) => tracing::warn!("reconcile_area {}: {}", area_root.display(), e),
        }
    }
    if !dump_info_areas.is_empty() {
        code_index_core::logging::stage_add("опись состава", started.elapsed());
        code_index_core::logging::stage_set_detail(
            "опись состава",
            code_index_core::logging::plural(
                dump_info_areas.len() as u64,
                "область",
                "области",
                "областей",
            ),
        );
    }
    // Точечный upsert перечня/синонима/владельца по каждому изменённому объекту.
    // Идёт ПОСЛЕ config_changed-блока: если тот сделал полный reinsert (sub_config
    // там всегда '' — Configuration.xml не знает ObjectBelonging), upsert поверх
    // выставит корректного владельца Native-объектам.
    for p in &all_object_xmls {
        if deleted.contains(p) {
            remove_missing_descriptor(repo_root, conn, &roots, p)?;
        }
        let t = std::time::Instant::now();
        if let Err(e) = upsert_metadata_object(repo_root, conn, &roots, p) {
            tracing::warn!("upsert_metadata_object {}: {}", p.display(), e);
        }
        code_index_core::logging::stage_add("объекты", t.elapsed());
    }
    for p in &object_xmls {
        let t = std::time::Instant::now();
        update_data_links_for_object(conn, &roots, p)?;
        code_index_core::logging::stage_add("связи данных", t.elapsed());
        let t = std::time::Instant::now();
        update_object_attributes_for_object(repo_root, conn, &roots, p)?;
        code_index_core::logging::stage_add("структура объектов", t.elapsed());
    }
    for p in &form_xmls {
        let t = std::time::Instant::now();
        update_metadata_forms_for_file(repo_root, conn, &roots, p)?;
        code_index_core::logging::stage_add("формы", t.elapsed());
    }
    for p in &template_xmls {
        let t = std::time::Instant::now();
        update_object_template_for_file(repo_root, conn, p)?;
        code_index_core::logging::stage_add("макеты", t.elapsed());
    }
    for p in &dcs_contents {
        let t = std::time::Instant::now();
        if let Err(e) = update_dcs_for_config_template(repo_root, conn, p) {
            tracing::warn!("dcs {}: {}", p.display(), e);
        }
        code_index_core::logging::stage_add("схемы компоновки", t.elapsed());
    }
    for p in &sub_xmls {
        let t = std::time::Instant::now();
        update_event_subscription_for_file(repo_root, conn, p)?;
        code_index_core::logging::stage_add("подписки", t.elapsed());
    }
    for (имя, сколько) in [
        ("объекты", all_object_xmls.len()),
        ("связи данных", object_xmls.len()),
        ("структура объектов", object_xmls.len()),
        ("формы", form_xmls.len()),
        ("подписки", sub_xmls.len()),
    ] {
        if сколько > 0 {
            code_index_core::logging::stage_set_detail(
                имя,
                code_index_core::logging::plural(сколько as u64, "файл", "файла", "файлов"),
            );
        }
    }
    // .bsl — точечный per-file апдейт слоя direct (O(рёбер файла)) + обратного
    // индекса использований объектов МД в коде (metadata_code_usages).
    // Кэш configVersion по sub-config на время батча — ConfigDumpInfo.xml один
    // на sub-config, парсить его на каждый .bsl большой пачки расточительно.
    let mut cfgver_cache: std::collections::HashMap<
        std::path::PathBuf,
        std::collections::HashMap<String, String>,
    > = std::collections::HashMap::new();
    let mut per_file_graph = std::time::Duration::ZERO;
    // На большой пачке пофайловый обход идёт минутами, и без отметок журнал
    // молчит от начала до конца — по нему не отличить медленную работу от
    // зависшей. Отчёт по времени, а не по числу файлов: на лёгких файлах шаг
    // в штуках сыплет строками, на тяжёлых молчит.
    let mut progress = code_index_core::logging::Heartbeat::every_secs(5);
    let mut files_done = 0usize;
    // Отметка для строки состояния демона. Ставится один раз на весь цикл, а не
    // по слоям: слои чередуются на каждом файле, и отметка менялась бы тысячи
    // раз в секунду, ничего не сообщая.
    code_index_core::logging::stage_begin("точечное обновление надстройки");
    // База прежней версии несёт ключ metadata_modules без extension_name, и
    // точечная запись строки модуля падает на ON CONFLICT. Перенос ключа делают
    // полные проходы, а до них дело может не дойти вовсе — зовём и здесь.
    if !bsl_paths.is_empty() {
        if let Err(e) = migrate_metadata_modules_key_tx(conn) {
            tracing::warn!("migrate_metadata_modules_key: {}", e);
        }
    }
    for p in &bsl_paths {
        files_done += 1;
        if progress.due() {
            tracing::info!(
                "точечное обновление надстройки: обработано {} из {} файлов",
                files_done,
                bsl_paths.len()
            );
        }
        let t = std::time::Instant::now();
        update_call_graph_direct_for_file(repo_root, conn, p)?;
        per_file_graph += t.elapsed();
        code_index_core::logging::stage_add("граф вызовов", t.elapsed());
        let t = std::time::Instant::now();
        update_code_usages_for_file(repo_root, conn, p)?;
        code_index_core::logging::stage_add("использования в коде", t.elapsed());
        let t = std::time::Instant::now();
        update_procedure_terms_for_file(repo_root, conn, p)?;
        code_index_core::logging::stage_add("термины процедур", t.elapsed());
        // Точечное ведение metadata_modules (dbgs): завести/обновить строку
        // модуля этого .bsl. Superset при живом config_changed-триггере.
        let t = std::time::Instant::now();
        if let Err(e) = update_metadata_module_for_file(repo_root, conn, p, &mut cfgver_cache) {
            tracing::warn!("update_metadata_module_for_file {}: {}", p.display(), e);
        }
        code_index_core::logging::stage_add("модули", t.elapsed());
    }
    if !bsl_paths.is_empty() {
        let сколько =
            code_index_core::logging::plural(bsl_paths.len() as u64, "файл", "файла", "файлов");
        for имя in [
            "граф вызовов",
            "использования в коде",
            "термины процедур",
            "модули",
        ] {
            code_index_core::logging::stage_set_detail(имя, сколько.clone());
        }
        tracing::debug!(
            "граф вызовов, пофайловая часть: {} мс на {} файлов",
            per_file_graph.as_millis(),
            bsl_paths.len()
        );
    }
    // XML-выгрузка: ссылки в коде, живущие в формах/стилях/картинках
    // (`CommonPicture.X`, `style:X`). Тот же пофайловый разбор, что у .bsl.
    if !usage_xml_paths.is_empty() {
        let t = std::time::Instant::now();
        for p in &usage_xml_paths {
            if let Err(e) = update_code_usages_for_file(repo_root, conn, p) {
                tracing::warn!("update_code_usages_for_file (XML) {}: {}", p.display(), e);
            }
        }
        code_index_core::logging::stage_add("использования в коде (XML)", t.elapsed());
        code_index_core::logging::stage_set_detail(
            "использования в коде (XML)",
            code_index_core::logging::plural(
                usage_xml_paths.len() as u64,
                "файл",
                "файла",
                "файлов",
            ),
        );
    }
    // Пофайловый обход закончен — дальше общий на всю пачку резолв адресов.
    code_index_core::logging::stage_begin("резолв адресов вызовов");
    // Этап 4e ОДИН раз на батч: резолв callee_proc_key новых direct-рёбер +
    // отсев балласта (тот же хелпер, что в полном пересборе). Пофайловый цикл
    // выше кладёт лишь сырые рёбра с NULL-адресом (дёшево, по индексам); тяжёлый
    // глобальный резолв (build_common_module_methods + resolve_* + prune_*) идёт
    // здесь единожды — вместо N-кратного повтора на каждый файл (была
    // квадратичная деградация на bulk-батче в тысячи файлов).
    let t = std::time::Instant::now();
    if !bsl_paths.is_empty() {
        refresh_batch_call_graph(conn, &bsl_batch, modules_before)?;
    }
    // Слой extension_override зависит от functions.override_* (обновляется
    // core-индексатором при правке .bsl) — полный пересбор дёшев (один SELECT).
    if !bsl_paths.is_empty() {
        rebuild_call_graph_extension_override(conn)?;
    }
    if !form_xmls.is_empty() {
        rebuild_call_graph_form_event(conn)?;
    }
    if !sub_xmls.is_empty() {
        rebuild_call_graph_subscription(conn)?;
    }
    code_index_core::logging::stage_add("граф вызовов", t.elapsed());
    // Конфиг-уровневые источники: полный пересбор затронутой таблицы. Каждая
    // функция сносит только свои строки (data_links config link_kind / всю
    // role_rights), не трогая объектные рёбра графа данных. Обход дерева —
    // один на обе фазы, и только если хотя бы одна из них реально нужна.
    if refs_dirty || roles_dirty {
        let scan = RepoScan::build(repo_root);
        if refs_dirty {
            let t = std::time::Instant::now();
            index_subscription_defined_types(&scan, conn)?;
            index_metadata_refs(&scan, conn)?;
            code_index_core::logging::stage_add("связи конфигурации", t.elapsed());
        }
        if roles_dirty {
            let t = std::time::Instant::now();
            index_role_rights(&scan, conn)?;
            code_index_core::logging::stage_add("права ролей", t.elapsed());
        }
    }
    // Освежить статистику планировщика, если графовые таблицы (data_links /
    // proc_call_graph) разъехались со статистикой в ≥1.5× (например, bulk-залив
    // расширений). Только когда рёбра реально могли измениться в этом батче.
    if !dump_info_areas.is_empty() || !bsl_paths.is_empty() || !object_xmls.is_empty() || refs_dirty
    {
        let t = std::time::Instant::now();
        if let Err(e) = maybe_analyze_graph_tables(conn) {
            tracing::warn!("maybe_analyze_graph_tables: {}", e);
        }
        code_index_core::logging::stage_add("статистика", t.elapsed());
    }
    Ok(())
}

/// Итог сверки одной области: сколько строк реестра добавлено/обновлено/убрано и
/// сколько объектов реально удалено каскадом / пере-собрано после ухода
/// заимствователя. Для логов и тестов.
#[derive(Default, Debug)]
pub(crate) struct ReconcileStats {
    pub(crate) added: usize,
    pub(crate) updated: usize,
    pub(crate) removed: usize,
    pub(crate) deleted_objects: usize,
    pub(crate) remerged_objects: usize,
}

/// Метаданные объекта по его singular full_name (`Catalog.X`) из
/// `metadata_objects`: (meta_type, name-stem, дом = `sub_config`). `None` — если
/// строки нет (значит full_name — под-элемент/модуль, а не самостоятельный объект).
pub(crate) fn lookup_object_meta(
    conn: &rusqlite::Connection,
    full_name: &str,
) -> Option<(String, String, String)> {
    match conn.query_row(
        "SELECT meta_type, name, sub_config FROM metadata_objects WHERE repo = ? AND full_name = ?",
        params![REPO_DEFAULT, full_name],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        },
    ) {
        Ok(v) => Some(v),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => {
            tracing::warn!("lookup_object_meta {}: {}", full_name, e);
            None
        }
    }
}

/// A standalone delete can arrive without a manifest change. Do not remove
/// a shared object on loss of one extension, a transient I/O error, a nested
/// lookalike XML, or a rename that already restored the descriptor.
fn remove_missing_descriptor(
    repo: &Path,
    conn: &rusqlite::Connection,
    roots: &[std::path::PathBuf],
    xml: &Path,
) -> Result<()> {
    let Some((kind, full)) = object_full_name_any(xml) else {
        return Ok(());
    };
    let Some(root) = xml.parent().and_then(Path::parent) else {
        return Ok(());
    };
    if root != repo && !roots.iter().any(|r| r == root) {
        return Ok(());
    }
    let Ok(relative) = xml.strip_prefix(root) else {
        return Ok(());
    };
    for base in roots.iter().map(|p| p.as_path()).chain([repo]) {
        let file = base.join(relative);
        if file.try_exists()? || equivalent_path(&file).is_some_and(|p| p.is_file()) {
            return Ok(());
        }
    }
    if let Some((actual, name, _)) = lookup_object_meta(conn, &full) {
        if actual == kind {
            delete_object_cascade(conn, &full, kind, &name)?;
        }
    }
    Ok(())
}

/// Каскадное удаление объекта — когда его уронила ДОМАШНЯЯ область (реальное
/// удаление). Сносит: строку объекта, связи данных в обе стороны, формы, модули
/// и ВСЕ строки объекта (сам + под-элементы) во ВСЕХ областях реестра. Роли и
/// конфиг-связи не трогаем — их ведут отдельные проходы. Граф вызовов модулей
/// чистится по удалению .bsl-файлов (direct_edge_files).
pub(crate) fn delete_object_cascade(
    conn: &rusqlite::Connection,
    full_name: &str,
    meta_type: &str,
    name: &str,
) -> Result<()> {
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM metadata_objects WHERE repo = ? AND full_name = ?",
        params![REPO_DEFAULT, full_name],
    )?;
    // Макеты объекта — его же строки перечня (`<Объект>.Template.<Имя>`).
    conn.execute(
        "DELETE FROM metadata_objects \
         WHERE repo = ? AND meta_type = 'Template' AND full_name LIKE ? ESCAPE '\\'",
        params![
            REPO_DEFAULT,
            format!("{}.Template.%", like_escape(full_name))
        ],
    )?;
    conn.execute(
        "DELETE FROM data_links WHERE repo = ? AND (from_object = ? OR to_object = ?)",
        params![REPO_DEFAULT, full_name, full_name],
    )?;
    // Строки схем компоновки объекта (и общих макетов, владелец которых — сам
    // макет) уносим вместе с объектом; его рёбра `dcs_query` уже унёс DELETE
    // строкой выше.
    delete_dcs_for_owner(conn, full_name)?;
    if let Some(folder) = plural_folder(meta_type) {
        let plural = format!("{}.{}", folder, name);
        conn.execute(
            "DELETE FROM metadata_forms WHERE repo = ? AND owner_full_name = ?",
            params![REPO_DEFAULT, &plural],
        )?;
        conn.execute(
            "DELETE FROM metadata_modules WHERE repo = ? AND object_name = ?",
            params![REPO_DEFAULT, &plural],
        )?;
    }
    // Признаки неполного разбора файлов объекта (#138) уходят вместе с ним.
    clear_parse_issues(conn, ISSUE_OBJECT, Some(full_name))?;
    // Сам объект + его под-элементы/модули (`X.*`) во ВСЕХ областях реестра.
    conn.execute(
        "DELETE FROM config_manifest WHERE repo = ? AND (full_name = ? OR full_name LIKE ? ESCAPE '\\')",
        params![REPO_DEFAULT, full_name, format!("{}.%", like_escape(full_name))],
    )?;
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Пере-сборка объекта после ухода ЗАИМСТВОВАТЕЛЯ (дом жив): объект не удаляем,
/// перечитываем перечень/синоним/владельца и структуру реквизитов по ОСТАВШИМСЯ
/// на диске областям (упавшая копия расширения уже исчезла с диска, мердж её не
/// подхватит). Переиспользует пофайловые `upsert_metadata_object` +
/// `update_object_attributes_for_object` (каждая ведёт свою транзакцию).
pub(crate) fn remerge_object(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[std::path::PathBuf],
    full_name: &str,
    meta_type: &str,
    name: &str,
    cfgver_cache: &mut std::collections::HashMap<
        std::path::PathBuf,
        std::collections::HashMap<String, String>,
    >,
) -> Result<()> {
    let folder = match plural_folder(meta_type) {
        Some(f) => f,
        None => return Ok(()),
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
        None => format!("{}/{}.xml", folder, name),
    };
    let xml_path = roots
        .iter()
        .map(|root| root.join(&rel))
        .find(|p| p.is_file());
    let xml_path = match xml_path {
        Some(p) => p,
        None => return Ok(()), // корневого XML нет (объект без структуры) — пере-сливать нечего
    };
    upsert_metadata_object(repo_root, conn, roots, &xml_path)?;
    update_object_attributes_for_object(repo_root, conn, roots, &xml_path)?;
    // data_links симметрично attributes_json: пересобрать по оставшимся копиям.
    // Первично для ухода заимствователя, когда delete объектного XML watcher-ом
    // не доставлен (надёжный сигнал — MODIFY описи → сюда). Идемпотентно при
    // повторной пересборке в этой же пачке.
    update_data_links_for_object(conn, roots, &xml_path)?;
    // metadata_modules симметрично: пересобрать модули объекта по оставшимся
    // копиям (DELETE + обход .bsl во всех roots). Без этого config_version
    // модулей формы заимствователя устаревал бы при уходе — расхождение с полным
    // reindex, пойман федеративным smoke на типовой торговой конфигурации.
    update_metadata_modules_for_object(repo_root, conn, roots, &xml_path, cfgver_cache)?;
    Ok(())
}

/// Сверка ОДНОЙ области: свежая опись `ConfigDumpInfo.xml` ↔ строки этой области
/// в реестре. Появились/изменились → правим ТОЛЬКО реестр (объектные файлы
/// приедут своим ходом через пофайловую обработку). Пропали → приводим реестр к
/// свежему виду, а по индексу действуем ТОЛЬКО для пропавших ОБЪЕКТОВ по правилу
/// дома (`metadata_objects.sub_config`): дом уронил → каскадное удаление;
/// заимствователь уронил → пере-сборка. Пропавшие под-элементы — только реестр
/// (их объект-владелец чинит своя пофайловая обработка, Вариант А).
pub(crate) fn reconcile_area(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[std::path::PathBuf],
    area_root: &Path,
) -> Result<ReconcileStats> {
    let area = compute_extension_name(repo_root, area_root);
    // Опись могла исчезнуть (область целиком удалена в этом батче) → трактуем как
    // пустую: все прежние строки области — пропавшие, объекты чистятся по дому.
    let fresh: std::collections::HashMap<String, String> =
        if area_root.join("ConfigDumpInfo.xml").is_file() {
            parse_config_dump_info_rows(area_root)?
                .into_iter()
                .collect()
        } else {
            std::collections::HashMap::new()
        };

    let mut old: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT full_name, config_version FROM config_manifest WHERE repo = ? AND area = ?",
        )?;
        let rows = stmt.query_map(params![REPO_DEFAULT, &area], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (fnm, cv) = row?;
            old.insert(fnm, cv);
        }
    }

    let mut stats = ReconcileStats::default();
    // Кэш описей sub-config'ов на всю область — общий для пере-сборки
    // metadata_modules всех объектов (parse_config_dump_info дорогой, не читаем
    // одну опись повторно для каждого объекта/модуля).
    let mut cfgver_cache: std::collections::HashMap<
        std::path::PathBuf,
        std::collections::HashMap<String, String>,
    > = std::collections::HashMap::new();

    // 1) Пропавшие строки — индексные действия только для объектов (по дому).
    //    Каскад/пере-сборка ведут собственные транзакции, поэтому делаем их ДО
    //    транзакции синхронизации реестра (шаг 2).
    for full_name in old.keys() {
        if fresh.contains_key(full_name) {
            continue;
        }
        stats.removed += 1;
        if let Some((meta_type, name, home)) = lookup_object_meta(conn, full_name) {
            if area == home {
                delete_object_cascade(conn, full_name, &meta_type, &name)?;
                stats.deleted_objects += 1;
            } else {
                remerge_object(
                    repo_root,
                    conn,
                    roots,
                    full_name,
                    &meta_type,
                    &name,
                    &mut cfgver_cache,
                )?;
                stats.remerged_objects += 1;
            }
        }
        // под-элемент/модуль → никаких индексных действий (Вариант А), только реестр ниже
    }

    // 2) Синхронизация реестра ЭТОЙ области под свежую опись (точечный diff).
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    {
        let mut del = conn
            .prepare("DELETE FROM config_manifest WHERE repo = ? AND area = ? AND full_name = ?")?;
        for full_name in old.keys() {
            if !fresh.contains_key(full_name) {
                del.execute(params![REPO_DEFAULT, &area, full_name])?;
            }
        }
    }
    {
        let mut ins = conn.prepare(
            "INSERT INTO config_manifest (repo, area, full_name, config_version) \
             VALUES (?, ?, ?, ?) \
             ON CONFLICT(repo, area, full_name) DO UPDATE SET config_version = excluded.config_version",
        )?;
        for (full_name, cv) in &fresh {
            match old.get(full_name) {
                Some(oldcv) if oldcv == cv => {}
                Some(_) => {
                    ins.execute(params![REPO_DEFAULT, &area, full_name, cv])?;
                    stats.updated += 1;
                }
                None => {
                    ins.execute(params![REPO_DEFAULT, &area, full_name, cv])?;
                    stats.added += 1;
                }
            }
        }
    }
    conn.execute("COMMIT", [])?;

    Ok(stats)
}

/// Per-file обновление `metadata_code_usages` для одного `.bsl`/`.xml`: снести
/// прежние строки файла и переразобрать (или просто снести, если файл удалён).
/// Разборщик выбирается по расширению: тела модулей — `extract_code_usages`,
/// XML-выгрузка — `extract_xml_usages` (формы/стили/картинки).
pub(crate) fn update_code_usages_for_file(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    bsl_path: &Path,
) -> Result<()> {
    let rel = rel_path(repo_root, bsl_path);
    let is_xml = bsl_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xml"));
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM metadata_code_usages WHERE repo = ?1 AND file_path = ?2",
        params![REPO_DEFAULT, &rel],
    )?;
    if bsl_path.is_file() {
        if let Ok(content) = std::fs::read_to_string(bsl_path) {
            let usages = if is_xml {
                crate::code_usages::extract_xml_usages(&content)
            } else {
                let owner_ref = crate::code_usages::owner_ref_from_path(&rel);
                extract_code_usages_for_index(&content, owner_ref.as_deref())
            };
            if !usages.is_empty() {
                let mut stmt = conn.prepare(
                    "INSERT INTO metadata_code_usages \
                     (repo, object_ref, object_ref_key, member_path, usage_kind, file_path, line) \
                     VALUES (?, ?, ?, ?, ?, ?, ?)",
                )?;
                for u in usages {
                    stmt.execute(params![
                        REPO_DEFAULT,
                        &u.object_ref,
                        &u.object_ref_key,
                        &u.member_path,
                        u.usage_kind,
                        &rel,
                        u.line as i64,
                    ])?;
                }
            }
        }
    }
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Per-file обновление механических термов для одного `.bsl`: снести свои
/// (`mech:%`) строки файла и пересобрать по текущему состоянию `functions`
/// (или просто снести, если файл удалён). LLM-строки не трогаются.
pub(crate) fn update_procedure_terms_for_file(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    bsl_path: &Path,
) -> Result<()> {
    use crate::terms::{
        build_terms, extract_leading_comment, object_from_module_path, MECH_SIGNATURE,
    };

    let rel = rel_path(repo_root, bsl_path);
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    // proc_key имеет вид '<rel>::<proc>'. Прежнее `proc_key LIKE ?||'::%'` делало
    // SCAN всей procedure_enrichment (LIKE в SQLite case-insensitive → индекс
    // idx_pe_proc_key НЕ используется). На массовом deleted-батче это квадратично:
    // каждый удалённый .bsl сканировал ~260K строк (1446 файлов git-pull → минуты).
    // Range по префиксу '<rel>::' идёт через индекс (SEARCH вместо SCAN): нижняя
    // граница '<rel>::', верхняя '<rel>:;' (последний ':' префикса +1 = ';').
    // signature LIKE 'mech:%' остаётся доп-фильтром уже на строках одного файла.
    let pk_lo = format!("{}::", rel);
    let pk_hi = format!("{}:;", rel);
    conn.execute(
        "DELETE FROM procedure_enrichment \
         WHERE repo = ?1 AND proc_key >= ?2 AND proc_key < ?3 AND signature LIKE 'mech:%'",
        params![REPO_DEFAULT, &pk_lo, &pk_hi],
    )?;
    if bsl_path.is_file() {
        let procs: Vec<(String, i64)> = {
            let mut stmt = conn.prepare(
                "SELECT f.name, COALESCE(f.line_start, 0) FROM functions f \
                 JOIN files fl ON fl.id = f.file_id WHERE fl.path = ?1",
            )?;
            let rows = stmt.query_map(params![&rel], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            rows.flatten().collect()
        };
        if !procs.is_empty() {
            let lines: Vec<String> = std::fs::read_to_string(bsl_path)
                .map(|c| c.lines().map(String::from).collect())
                .unwrap_or_default();
            let object = object_from_module_path(&rel);
            let synonym: Option<String> = object.as_ref().and_then(|(mt, nm)| {
                conn.query_row(
                    "SELECT synonym FROM metadata_objects WHERE repo = ?1 AND full_name = ?2",
                    params![REPO_DEFAULT, format!("{}.{}", mt, nm)],
                    |r| r.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten()
            });
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let mut ins = conn.prepare(
                "INSERT INTO procedure_enrichment (repo, proc_key, terms, signature, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(repo, proc_key) DO NOTHING",
            )?;
            for (name, line_start) in &procs {
                let comment = extract_leading_comment(&lines, (*line_start).max(0) as usize);
                let terms = build_terms(
                    name,
                    object.as_ref().map(|(_, nm)| nm.as_str()),
                    synonym.as_deref(),
                    comment.as_deref(),
                );
                if terms.is_empty() {
                    continue;
                }
                let proc_key = format!("{}::{}", rel, name);
                ins.execute(params![REPO_DEFAULT, proc_key, terms, MECH_SIGNATURE, now])?;
            }
        }
    }
    conn.execute("COMMIT", [])?;
    Ok(())
}

// ── Инкрементальное обновление для выгрузки 1C:EDT ───────────────────────────
//
// Роль служебной описи выгрузки здесь играет само дерево файлов: объект
// считается удалённым, когда исчезает его `<Имя>.mdo`. Отдельного реестра
// областей в этом формате не существует, поэтому сверять нечего и не с чем.

/// Тип метаданных по имени папки выгрузки (`Catalogs` → `Catalog`).
fn edt_meta_type_by_folder(folder: &str) -> Option<&'static str> {
    ALL_OBJECT_FOLDERS
        .iter()
        .find(|(f, _)| *f == folder)
        .map(|(_, t)| *t)
}

/// Разобрать путь описания объекта `<Папка типа>/<Имя>/<Имя>.mdo`.
/// Возвращает `(папка типа, имя объекта)`. Описание самой конфигурации и
/// прочие `.mdo` вне папок типов отсеиваются.
fn edt_object_from_mdo(path: &Path) -> Option<(String, String)> {
    let stem = path.file_stem()?.to_str()?;
    let obj_dir = path.parent()?;
    if obj_dir.file_name()?.to_str()? != stem {
        return None;
    }
    let folder = obj_dir.parent()?.file_name()?.to_str()?;
    edt_meta_type_by_folder(folder)?;
    Some((folder.to_string(), stem.to_string()))
}

/// Полное имя объекта EDT по пути его `.mdo`. Подсистема — с цепочкой
/// родителей (`Subsystem.A.Subsystem.B`, #120): папка `Subsystems` берётся у
/// основного проекта, а без него — самая верхняя папка с этим именем в пути.
fn edt_full_name(
    primary: Option<&Path>,
    mdo_path: &Path,
    meta_type: &str,
    obj_name: &str,
) -> Option<String> {
    if meta_type != "Subsystem" {
        return Some(format!("{}.{}", meta_type, obj_name));
    }
    let dir = match primary.map(|src| src.join("Subsystems")) {
        Some(d) if mdo_path.starts_with(&d) => d,
        _ => mdo_path
            .ancestors()
            .filter(|a| a.file_name().and_then(|s| s.to_str()) == Some("Subsystems"))
            .last()?
            .to_path_buf(),
    };
    subsystem_full_name(&dir, mdo_path)
}

/// Имя роли по пути `Roles/<Имя>/Rights.rights`.
fn edt_role_name(path: &Path) -> Option<String> {
    let role_dir = path.parent()?;
    let role = role_dir.file_name()?.to_str()?;
    if role_dir.parent()?.file_name()?.to_str()? != "Roles" {
        return None;
    }
    Some(role.to_string())
}

/// Завести/обновить один объект EDT по его `.mdo`: строка перечня, структура,
/// связи данных (объектные и конфигурационные), подписка на событие, паспорта
/// макетов. `repo_root` нужен паспортам макетов — путь их содержимого пишется
/// относительно корня репозитория.
fn upsert_edt_object(
    repo_root: &Path,
    primary: Option<&Path>,
    conn: &rusqlite::Connection,
    mdo_path: &Path,
    obj_name: &str,
) -> Result<()> {
    use crate::xml::edt_mdo;

    let content = match crate::xml::read_text(mdo_path) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("edt upsert read {}: {}", mdo_path.display(), e);
            return Ok(());
        }
    };
    let (meta_type, synonym, synonyms) = match edt_mdo::parse_mdo_header_labels(&content) {
        Some((mt, _name, syn, labels)) => (mt, syn, synonyms_json(&labels)),
        None => return Ok(()),
    };
    let Some(full_name) = edt_full_name(primary, mdo_path, &meta_type, obj_name) else {
        return Ok(());
    };
    let attributes_json = match edt_mdo::parse_mdo_structure_xml(&content) {
        Ok(s) if !s.is_empty() => Some(s.to_json().to_string()),
        Ok(_) => None,
        Err(e) => {
            tracing::warn!("edt structure {}: {}", mdo_path.display(), e);
            None
        }
    };

    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(
        "INSERT INTO metadata_objects \
         (repo, full_name, meta_type, name, synonym, attributes_json, synonyms_json) \
         VALUES (?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(repo, full_name) DO UPDATE SET \
             meta_type = excluded.meta_type, \
             name = excluded.name, \
             synonym = excluded.synonym, \
             attributes_json = excluded.attributes_json, \
             synonyms_json = excluded.synonyms_json",
        params![
            REPO_DEFAULT,
            &full_name,
            &meta_type,
            obj_name,
            synonym,
            attributes_json,
            synonyms
        ],
    )?;

    // Паспорта макетов объекта пересобираются целиком: их описания лежат в
    // этом же `.mdo`, а прежние строки могли остаться от прошлой версии файла
    // (удалённый или переименованный макет).
    //
    // Строки схем компоновки снимаются ДО переустановки паспортов — так
    // закрывается и переименование, и удаление макета в `.mdo`.
    delete_dcs_for_owner(conn, &full_name)?;
    conn.execute(
        "DELETE FROM metadata_objects \
         WHERE repo = ? AND meta_type = 'Template' AND full_name LIKE ? ESCAPE '\\'",
        params![
            REPO_DEFAULT,
            format!("{}.Template.%", like_escape(&full_name))
        ],
    )?;
    if let Some(obj_dir) = mdo_path.parent() {
        let tpls = edt_mdo::parse_mdo_templates(&content);
        for t in &tpls {
            let row = template_row_from_edt(repo_root, &full_name, obj_dir, t);
            insert_template_row(conn, &row)?;
        }
    }

    // Связи данных объекта пересобираются целиком: и объектные, и
    // конфигурационные лежат в этом же файле.
    conn.execute(
        "DELETE FROM data_links WHERE repo = ? AND from_object = ?",
        params![REPO_DEFAULT, &full_name],
    )?;
    {
        let mut ins_link = conn.prepare(
            "INSERT OR IGNORE INTO data_links \
             (repo, from_object, from_path, to_object, link_kind, is_composite, is_universal) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )?;
        match edt_mdo::parse_mdo_datalinks_xml(&content) {
            Ok(edges) => {
                for edge in edges {
                    ins_link.execute(params![
                        REPO_DEFAULT,
                        &full_name,
                        &edge.from_path,
                        &edge.to_object,
                        edge.link_kind,
                        edge.is_composite as i64,
                        edge.is_universal as i64,
                    ])?;
                }
            }
            Err(e) => tracing::warn!("edt data_links {}: {}", mdo_path.display(), e),
        }
        for (kind, to_object, from_path, is_composite, is_universal) in
            edt_mdo::parse_mdo_config_refs(&meta_type, &content)
        {
            ins_link.execute(params![
                REPO_DEFAULT,
                &full_name,
                &from_path,
                &to_object,
                kind,
                is_composite as i64,
                is_universal as i64,
            ])?;
        }
    }

    // Схемы компоновки макетов объекта пересобираются ПОСЛЕ связей данных, и
    // это обязательно: блок выше сносит ВСЕ рёбра объекта (`from_object = ?`)
    // и унёс бы вместе с ними только что записанные рёбра `dcs_query`.
    // Пересобираем сразу, не дожидаясь полного прохода: иначе после правки
    // `.mdo` строк схемы в индексе не было бы вовсе.
    if let Some(obj_dir) = mdo_path.parent() {
        for t in edt_mdo::parse_mdo_templates(&content) {
            if t.template_type != "DataCompositionSchema" {
                continue;
            }
            let dir = obj_dir.join("Templates").join(&t.name);
            let Some(abs) = template_content_in_dir(&dir) else {
                continue;
            };
            if !abs.is_file() {
                continue;
            }
            let target = DcsTarget {
                template_full_name: format!("{}.Template.{}", full_name, t.name),
                owner_full_name: full_name.clone(),
                content_rel: rel_path(repo_root, &abs),
                content_abs: abs,
            };
            rebuild_dcs_schema(conn, &target)?;
        }
    }

    if meta_type == "EventSubscription" {
        conn.execute(
            "DELETE FROM event_subscriptions WHERE repo = ? AND name = ?",
            params![REPO_DEFAULT, obj_name],
        )?;
        if let Some(sub) = edt_mdo::parse_mdo_event_subscription(&content) {
            let sources_json = serde_json::to_string(&sub.sources)?;
            conn.execute(
                "INSERT OR IGNORE INTO event_subscriptions \
                 (repo, name, event, handler_module, handler_proc, sources_json, adopted) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![
                    REPO_DEFAULT,
                    &sub.name,
                    &sub.event,
                    &sub.handler_module,
                    &sub.handler_proc,
                    &sources_json,
                    sub.adopted
                ],
            )?;
        }
    }
    backfill_data_link_keys(conn)?;
    crate::schema::backfill_metadata_object_keys(conn)?;
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Убрать объект EDT, чей `.mdo` исчез: строку перечня, его связи, модули и
/// подписку. Формы обновляются отдельно по вкладам всех проектов.
fn delete_edt_object(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    primary: Option<&Path>,
    mdo_path: &Path,
    folder: &str,
    obj_name: &str,
) -> Result<()> {
    let meta_type = match edt_meta_type_by_folder(folder) {
        Some(t) => t,
        None => return Ok(()),
    };
    let Some(full_name) = edt_full_name(primary, mdo_path, meta_type, obj_name) else {
        return Ok(());
    };
    let owner_key = format!("{}.{}", folder, obj_name);

    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM metadata_objects WHERE repo = ? AND full_name = ?",
        params![REPO_DEFAULT, &full_name],
    )?;
    // Макеты объекта — его же строки перечня (`<Объект>.Template.<Имя>`).
    conn.execute(
        "DELETE FROM metadata_objects \
         WHERE repo = ? AND meta_type = 'Template' AND full_name LIKE ? ESCAPE '\\'",
        params![
            REPO_DEFAULT,
            format!("{}.Template.%", like_escape(&full_name))
        ],
    )?;
    conn.execute(
        "DELETE FROM data_links WHERE repo = ? AND from_object = ?",
        params![REPO_DEFAULT, &full_name],
    )?;
    // Строки схем компоновки объекта уходят вместе с объектом.
    delete_dcs_for_owner(conn, &full_name)?;
    // Модули объекта: и собственные (`Catalogs.X.ObjectModule`), и модули его
    // форм и команд (`Catalogs.X.Form.Y.FormModule`). Только из каталога этого
    // проекта: одноимённые модули другого проекта EDT (#137) остаются.
    let obj_dir = mdo_path
        .parent()
        .map(|dir| rel_path(repo_root, dir))
        .unwrap_or_default();
    conn.execute(
        "DELETE FROM metadata_modules WHERE repo = ? \
         AND (object_name = ? OR object_name LIKE ?) AND code_path LIKE ? ESCAPE '\\'",
        params![
            REPO_DEFAULT,
            &owner_key,
            format!("{}.%", owner_key),
            format!("{}/%", like_escape(&obj_dir))
        ],
    )?;
    if meta_type == "EventSubscription" {
        conn.execute(
            "DELETE FROM event_subscriptions WHERE repo = ? AND name = ?",
            params![REPO_DEFAULT, obj_name],
        )?;
    }
    if meta_type == "Role" {
        clear_role_rights(conn, Some(obj_name))?;
    }
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Обновить права одной роли EDT по её `Rights.rights` (или убрать, если файл
/// исчез). Точечно: пересборка всей таблицы прав тут не нужна.
fn update_edt_role_rights(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    rights_path: &Path,
) -> Result<()> {
    let role_name = match edt_role_name(rights_path) {
        Some(v) => v,
        None => return Ok(()),
    };
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    clear_role_rights(conn, Some(&role_name))?;
    let source = rel_path(repo_root, rights_path);
    match crate::xml::metadata_refs::parse_role_access_file(rights_path) {
        Ok(Some(access)) => {
            insert_role_access(conn, &role_name, access, &source)?;
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!("edt role_rights {}: {}", rights_path.display(), e);
            let message = format!("файл прав не прочитан: {}", e.root_cause());
            set_parse_issue(conn, &source, ISSUE_RIGHTS, &role_name, Some(&message))?;
        }
    }
    backfill_role_right_keys(conn)?;
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Обновить паспорт одного макета EDT по файлу его содержимого (или убрать
/// паспорт, если файл исчез).
///
/// Описание макета живёт в `.mdo` объекта-владельца, поэтому читаем его и
/// берём имя/вид оттуда. Объект удалён — паспорта уже снял `delete_edt_object`,
/// здесь делать нечего.
fn update_edt_template_for_file(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    path: &Path,
) -> Result<()> {
    let Some((full_name, template_name)) = edt_template_ident(path) else {
        return Ok(());
    };
    let Some(obj_dir) = path
        .parent()
        .and_then(|d| d.parent())
        .and_then(|d| d.parent())
    else {
        return Ok(());
    };
    let Some(obj_name) = obj_dir.file_name().and_then(|s| s.to_str()) else {
        return Ok(());
    };
    let mdo = obj_dir.join(format!("{}.mdo", obj_name));
    let content = match crate::xml::read_text(&mdo) {
        Ok(c) => c,
        // Объект удалён вместе с макетами — их паспорта снял delete_edt_object.
        Err(_) => return Ok(()),
    };
    let template_full = format!("{}.Template.{}", full_name, template_name);

    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM metadata_objects WHERE repo = ? AND meta_type = 'Template' AND full_name = ?",
        params![REPO_DEFAULT, &template_full],
    )?;
    // У удалённого файла содержимого паспорт получит причину «нет файла
    // содержимого», у нового — размер и путь.
    if let Some(t) = crate::xml::edt_mdo::parse_mdo_templates(&content)
        .into_iter()
        .find(|t| t.name == template_name)
    {
        let row = template_row_from_edt(repo_root, &full_name, obj_dir, &t);
        insert_template_row(conn, &row)?;
    }
    crate::schema::backfill_metadata_object_keys(conn)?;
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Полное имя владельца макета EDT и имя макета по пути файла его содержимого
/// (`<Папка типа>/<Объект>/Templates/<Имя>/Template.<ext>`). `None`, если
/// раскладка не та или описание объекта (`.mdo`) уже исчезло.
///
/// Вывод вынесен отдельно: одним и тем же разбором пути пользуются и обновление
/// паспорта макета, и пересборка строк схемы компоновки.
fn edt_template_ident(path: &Path) -> Option<(String, String)> {
    let template_name = path.parent()?.file_name()?.to_str()?.to_string();
    let obj_dir = path.parent()?.parent()?.parent()?;
    let obj_name = obj_dir.file_name()?.to_str()?;
    let mdo = obj_dir.join(format!("{}.mdo", obj_name));
    let content = crate::xml::read_text(&mdo).ok()?;
    let (meta_type, _name, _syn) = crate::xml::edt_mdo::parse_mdo_header(&content)?;
    Some((format!("{}.{}", meta_type, obj_name), template_name))
}

/// Пересобрать `dcs_*` макета EDT по файлу его содержимого.
fn update_dcs_for_edt_template(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    path: &Path,
) -> Result<()> {
    let Some((owner, template_name)) = edt_template_ident(path) else {
        return Ok(());
    };
    let template_full = format!("{}.Template.{}", owner, template_name);
    update_dcs_content(
        conn,
        &DcsTarget {
            template_full_name: template_full,
            owner_full_name: owner,
            content_rel: rel_path(repo_root, path),
            content_abs: path.to_path_buf(),
        },
    )
}

/// Инкрементальное обновление extras для батча выгрузки 1C:EDT.
#[cfg(test)]
pub(crate) fn run_incremental_extras_edt(
    repo_root: &Path,
    storage: &mut Storage,
    changed: &[std::path::PathBuf],
    deleted: &[std::path::PathBuf],
) -> Result<()> {
    let edt_srcs = super::edt_srcs_known(repo_root, storage.conn());
    if edt_srcs.is_empty() {
        return run_edt_batch(repo_root, None, storage, changed, deleted);
    }
    run_edt_incremental(repo_root, &edt_srcs, storage, changed, deleted)
}

/// Инкремент выгрузки EDT. Точечное обновление рассчитано на один проект; при
/// нескольких проектах (#137) пачка, затронувшая что-либо вне `.bsl`
/// основного проекта, пересобирает слой целиком — тем же путём, что полный
/// проход, поэтому итог совпадает с ним и по составу, и по приоритету
/// основы над расширением.
fn run_edt_incremental(
    repo_root: &Path,
    edt_srcs: &[std::path::PathBuf],
    storage: &mut Storage,
    changed: &[std::path::PathBuf],
    deleted: &[std::path::PathBuf],
) -> Result<()> {
    let primary = &edt_srcs[0];
    // Появился или исчез маркер проекта — меняется сам набор проектов.
    let marker_touched = changed
        .iter()
        .chain(deleted)
        .any(|p| super::edt_forms::marker_root(p).is_some());
    if marker_touched && (edt_srcs.len() > 1 || changed.iter().any(|p| !p.starts_with(primary))) {
        return super::run_index_extras(repo_root, storage);
    }
    if edt_srcs.len() > 1 {
        // Точечный путь уже многопроектный для модулей и форм; объекты
        // (`.mdo`), права и макеты он пишет только по основному проекту.
        let in_primary = |p: &std::path::PathBuf| {
            p.starts_with(primary) && !edt_srcs[1..].iter().any(|other| p.starts_with(other))
        };
        let pointwise = |p: &std::path::PathBuf| {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let metadata = ext.eq_ignore_ascii_case("mdo")
                || name == "Rights.rights"
                || p.file_stem().and_then(|s| s.to_str()) == Some("Template");
            in_primary(p) || !metadata
        };
        if !changed.iter().chain(deleted).all(pointwise) {
            tracing::info!(
                "edt: несколько проектов ({}), пачка затронула метаданные или другой \
                 проект — надстройка пересобирается целиком",
                edt_srcs.len()
            );
            return super::run_index_extras(repo_root, storage);
        }
    }
    run_edt_batch(repo_root, Some(primary), storage, changed, deleted)
}

fn run_edt_batch(
    repo_root: &Path,
    primary: Option<&Path>,
    storage: &mut Storage,
    changed: &[std::path::PathBuf],
    deleted: &[std::path::PathBuf],
) -> Result<()> {
    let mut bsl_changed: Vec<&std::path::PathBuf> = Vec::new();
    let mut bsl_deleted: Vec<&std::path::PathBuf> = Vec::new();
    let mut objects: Vec<(&std::path::PathBuf, String, String)> = Vec::new();
    let mut removed_objects = Vec::new();
    let mut forms: Vec<&std::path::PathBuf> = Vec::new();
    let mut roles: Vec<&std::path::PathBuf> = Vec::new();
    // Файлы содержимого макетов (`<Тип>/<Объект>/Templates/<Имя>/Template.<ext>`).
    let mut templates: Vec<&std::path::PathBuf> = Vec::new();

    let classify = |p: &std::path::PathBuf| -> (&'static str, Option<(String, String)>) {
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        // Макет: имя файла содержимого в EDT всегда `Template`, а папка
        // `<Имя>` лежит внутри папки `Templates` объекта. Расширение зависит
        // от вида макета (`.dcs` у схемы компоновки, `.mxlx` у табличного
        // документа, `.txt` у текстового, своё у двоичных данных), так что
        // опознаём по стему, а не по расширению.
        let in_templates = p
            .parent()
            .and_then(|d| d.parent())
            .and_then(|d| d.file_name())
            .and_then(|s| s.to_str())
            == Some("Templates");
        if in_templates && p.file_stem().and_then(|s| s.to_str()) == Some("Template") {
            ("template", None)
        } else if ext.eq_ignore_ascii_case("bsl") {
            ("bsl", None)
        } else if fname == "Form.form" {
            ("form", None)
        } else if fname == "Rights.rights" {
            ("rights", None)
        } else if ext == "mdo" {
            match edt_object_from_mdo(p) {
                Some(v) => ("object", Some(v)),
                None => ("skip", None),
            }
        } else {
            ("skip", None)
        }
    };

    for p in changed {
        match classify(p) {
            ("bsl", _) => bsl_changed.push(p),
            ("form", _) => forms.push(p),
            ("rights", _) => roles.push(p),
            ("template", _) => templates.push(p),
            ("object", Some((folder, name))) => objects.push((p, folder, name)),
            _ => {}
        }
    }
    for p in deleted {
        match classify(p) {
            ("bsl", _) => bsl_deleted.push(p),
            ("form", _) => forms.push(p),
            ("rights", _) => roles.push(p),
            ("template", _) => templates.push(p),
            ("object", Some((folder, name))) => removed_objects.push((p, folder, name)),
            _ => {}
        }
    }

    let conn = storage.conn();
    let bsl_batch: Vec<String> = bsl_changed
        .iter()
        .chain(bsl_deleted.iter())
        .map(|p| rel_path(repo_root, p))
        .collect();
    let modules_before = module_names(conn, &bsl_batch)?;

    let in_primary = |path: &Path| {
        primary.is_none_or(|src| {
            path.strip_prefix(src).is_ok_and(|relative| {
                let mut components = relative.components();
                components.next().is_some_and(|part| {
                    part.as_os_str()
                        .to_str()
                        .and_then(edt_meta_type_by_folder)
                        .is_some()
                })
            })
        })
    };
    for (path, folder, name) in removed_objects.iter().filter(|(p, _, _)| in_primary(p)) {
        if let Err(e) = delete_edt_object(repo_root, conn, primary, path, folder, name) {
            tracing::warn!("edt delete {}: {}", path.display(), e);
        }
    }
    for (path, _folder, name) in objects.iter().filter(|(p, _, _)| in_primary(p)) {
        if let Err(e) = upsert_edt_object(repo_root, primary, conn, path, name) {
            tracing::warn!("edt upsert {}: {}", path.display(), e);
        }
    }
    let form_rows_changed = if let Some(src) = primary {
        if changed
            .iter()
            .chain(deleted)
            .any(|p| super::edt_forms::marker_root(p).is_some())
        {
            super::edt_forms::index(&RepoScan::build(repo_root), src, conn)?;
            true
        } else if !forms.is_empty() || !objects.is_empty() || !removed_objects.is_empty() {
            super::edt_forms::update(
                repo_root,
                src,
                conn,
                &forms,
                objects
                    .iter()
                    .chain(&removed_objects)
                    .map(|(p, folder, name)| (p.as_path(), folder.as_str(), name.as_str())),
            )?
        } else {
            false
        }
    } else {
        false
    };
    for p in &roles {
        if let Err(e) = update_edt_role_rights(repo_root, conn, p) {
            tracing::warn!("edt rights {}: {}", p.display(), e);
        }
    }
    for p in &templates {
        if let Err(e) = update_edt_template_for_file(repo_root, conn, p) {
            tracing::warn!("edt template {}: {}", p.display(), e);
        }
        // Содержимое макета — отдельная сущность: у схемы компоновки по нему
        // пересобираются её строки `dcs_*` и рёбра `dcs_query`.
        if let Err(e) = update_dcs_for_edt_template(repo_root, conn, p) {
            tracing::warn!("edt dcs {}: {}", p.display(), e);
        }
    }

    // Код-слой: те же точечные обновления, что и у формата Конфигуратора —
    // они разбирают содержимое `.bsl`, а не раскладку выгрузки.
    if !bsl_changed.is_empty() {
        // Ключ metadata_modules прежней версии — см. ветку Конфигуратора.
        if let Err(e) = migrate_metadata_modules_key_tx(conn) {
            tracing::warn!("migrate_metadata_modules_key: {}", e);
        }
    }
    for p in &bsl_changed {
        update_call_graph_direct_for_file(repo_root, conn, p)?;
        update_code_usages_for_file(repo_root, conn, p)?;
        update_procedure_terms_for_file(repo_root, conn, p)?;
        if let Err(e) = update_metadata_module_for_file_edt(repo_root, conn, p) {
            tracing::warn!("edt module {}: {}", p.display(), e);
        }
    }
    for p in &bsl_deleted {
        update_call_graph_direct_for_file(repo_root, conn, p)?;
        let code_path = rel_path(repo_root, p);
        conn.execute(
            "DELETE FROM metadata_modules WHERE repo = ? AND code_path = ?",
            params![REPO_DEFAULT, &code_path],
        )?;
    }

    if !bsl_batch.is_empty() {
        refresh_batch_call_graph(conn, &bsl_batch, modules_before)?;
        rebuild_call_graph_extension_override(conn)?;
    }
    if form_rows_changed
        || bsl_changed.iter().chain(&bsl_deleted).any(|path| {
            path.file_name().is_some_and(|name| name == "Module.bsl")
                && path.with_file_name("Form.form").is_file()
        })
    {
        rebuild_call_graph_form_event(conn)?;
    }
    if !objects.is_empty() || !removed_objects.is_empty() {
        rebuild_call_graph_subscription(conn)?;
    }
    if !bsl_changed.is_empty() || !objects.is_empty() || !removed_objects.is_empty() {
        if let Err(e) = maybe_analyze_graph_tables(conn) {
            tracing::warn!("maybe_analyze_graph_tables: {}", e);
        }
    }
    Ok(())
}
