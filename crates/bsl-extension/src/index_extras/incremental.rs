//! Инкрементальное обновление по событиям наблюдателя: пофайловые ветки
//! и сверка состава области по описи выгрузки.

use crate::code_usages::extract_code_usages_for_index;
use crate::xml::config_dump_info::parse_config_dump_info_rows;
use crate::xml::event_subscriptions::parse_event_subscription_file;
use crate::xml::forms::parse_form_file;
use crate::xml::object_attributes::{parse_object_attributes_file, synonyms_json};
use anyhow::Result;
use code_index_core::indexer::{form_bin::is_bsl_module, hasher::module_text};
use code_index_core::storage::Storage;
use rusqlite::{params, OptionalExtension};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use unicode_normalization::UnicodeNormalization;

use super::*;

/// Per-object обновление `data_links` для одного объекта: удалить рёбра, которые
/// дал его XML, и переразобрать только этот XML. Покрывает и recorder-рёбра
/// (движения документа), т.к. они тоже имеют `from_object` = документ. Если файл
/// удалён — рёбра просто исчезают. Связи того же объекта из других файлов (состав
/// плана обмена, запросы схем компоновки) остаются: те файлы не менялись, и
/// вернуть их связи было бы некому (#162).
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
    let foreign = CONFIG_LINK_KINDS
        .iter()
        .chain([&DCS_LINK_KIND])
        .map(|kind| format!("'{kind}'"))
        .collect::<Vec<_>>()
        .join(",");
    conn.execute(
        &format!(
            "DELETE FROM data_links \
             WHERE repo = ?1 AND from_object = ?2 AND link_kind NOT IN ({foreign})"
        ),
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

#[cfg(test)]
pub(crate) fn upsert_metadata_object(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[std::path::PathBuf],
    xml_path: &Path,
) -> Result<()> {
    let listed = ListedObjects::new(roots);
    refresh_object_row(repo_root, conn, roots, &listed, xml_path, false).map(|_| ())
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
            for candidate in [
                dir.join("Form.xml"),
                dir.join("Ext/Form.xml"),
                dir.join("Ext/Form.bin"),
            ] {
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

/// Описание макета, которое взял бы полный проход: у заимствованного макета копий
/// несколько, и строку даёт первая область (#145). Копий нет — путь как есть.
fn template_copy(roots: &[std::path::PathBuf], descriptor: &Path) -> std::path::PathBuf {
    // `<Вид>/<Объект>/Templates/<Имя>.xml`
    let tail: Vec<_> = descriptor.components().rev().take(4).collect();
    let rel: std::path::PathBuf = tail.into_iter().rev().collect();
    roots
        .iter()
        .find_map(|root| equivalent_path(&root.join(&rel)).filter(|path| path.is_file()))
        .unwrap_or_else(|| descriptor.to_path_buf())
}

/// Паспорт макета после правки его содержимого: в нём путь и размер файла.
fn refresh_template_passport(conn: &rusqlite::Connection, row: &TemplateRow) -> Result<()> {
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM metadata_objects WHERE repo = ? AND meta_type = 'Template' AND full_name = ?",
        params![REPO_DEFAULT, &row.full_name],
    )?;
    insert_template_row(conn, row)?;
    conn.execute("COMMIT", [])?;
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
    roots: &[std::path::PathBuf],
    template_xml_path: &Path,
) -> Result<()> {
    let template_xml_path = &template_copy(roots, template_xml_path);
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

/// Обновить паспорт и `dcs_*` макета формата Конфигуратора по файлу его
/// СОДЕРЖИМОГО (`<…>/<Имя>/Ext/Template.<ext>`): макета объекта из папки
/// `Templates` или общего из `CommonTemplates`.
fn update_config_template_content(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[std::path::PathBuf],
    path: &Path,
) -> Result<()> {
    let Some(template_dir) = path.parent().and_then(|d| d.parent()) else {
        return Ok(());
    };
    let (Some(name), Some(templates_dir)) = (
        template_dir.file_name().and_then(|s| s.to_str()),
        template_dir.parent(),
    ) else {
        return Ok(());
    };
    // Общий макет — сам себе объект: владельца по пути у него нет.
    if templates_dir.file_name().and_then(|s| s.to_str()) == Some("CommonTemplates") {
        return update_dcs_for_common_template(repo_root, conn, roots, name);
    }
    let descriptor = template_copy(roots, &templates_dir.join(format!("{name}.xml")));
    let Some(owner) = template_owner_from_path(&descriptor) else {
        return Ok(());
    };
    let row = template_row_from_path(repo_root, &descriptor);
    if let Some(row) = &row {
        refresh_template_passport(conn, row)?;
    }
    let template_full_name = format!("{owner}.Template.{name}");
    // Вид макета — только из описания, как в полном проходе: описание оборвано или
    // макет другого вида — схемы нет (#176).
    match row.as_ref().and_then(|row| row.schema_content()) {
        Some(rel) => update_dcs_content(
            conn,
            &DcsTarget {
                template_full_name,
                owner_full_name: owner,
                content_rel: rel.to_string(),
                content_abs: repo_root.join(rel),
            },
        ),
        None => delete_dcs_for_template(conn, &template_full_name),
    }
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
    note_subscription_damage(repo_root, conn, xml_path)?;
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
/// папка `Ext`, а её прародитель лежит в `Templates` или `CommonTemplates`. Расширение не проверяем:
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
    matches!(
        ext_dir
            .parent()
            .and_then(|d| d.parent())
            .and_then(|d| d.file_name())
            .and_then(|s| s.to_str()),
        Some("Templates" | "CommonTemplates")
    )
}

/// Обновить справочник экспорта и пересчитать рёбра файлов пакета и зависящих
/// от них процедур. Сброс возвращает и рёбра, отброшенные прежним отсевом.
/// `before` — состояние модулей пакета до обновления надстройки: по нему находятся
/// исчезнувшие процедуры и модули расширений, у которых исчез модуль основы.
///
/// Возвращает `true`, если граф пересобран целиком вместе с остальными слоями.
fn refresh_batch_call_graph(
    conn: &rusqlite::Connection,
    batch: &[String],
    before: &ModulesBefore,
    rescoped: &[String],
) -> Result<bool> {
    let t = std::time::Instant::now();
    let _ = conn.execute("ROLLBACK", []);
    let tx = conn.unchecked_transaction()?;
    let mut affected = HashSet::new();
    let mut exports_by_file = std::collections::HashMap::new();
    let mut unchanged_managers = HashSet::new();
    for path in batch {
        let changes = update_exported_procs_for_file(&tx, path)?;
        affected.extend(changes.calls);
        if !changes.names.is_empty() {
            exports_by_file.insert(path.clone(), changes.names);
        }
        if changes.unchanged_manager {
            unchanged_managers.insert(path.as_str());
        }
    }
    if exported_procs_empty(&tx) {
        tracing::info!("справочник экспортных процедур пуст — собираю целиком");
        rebuild_exported_procs(&tx)?;
    }
    code_index_core::logging::stage_add("справочник экспортных", t.elapsed());

    let t = std::time::Instant::now();
    let Some(mut dependents) =
        dependents_by_rule(&tx, batch, before, &affected, &exports_by_file, rescoped)?
    else {
        drop(tx);
        build_call_graph(conn)?;
        return Ok(true);
    };
    create_batch_scope(&tx, batch)?;
    dependents.extend(module_variable_dependents(&tx, batch, &unchanged_managers)?);
    let mut modules = before.names.clone();
    modules.extend(module_names(&tx, batch)?);
    dependents.extend(base_module_dependents(&tx, batch, &modules)?);
    let dependents: Vec<Caller> = dependents.into_iter().collect();
    let found = t.elapsed();
    reset_direct_edges_of_callers(&tx, &dependents)?;
    extend_batch_scope(&tx, &dependents)?;
    tracing::debug!(
        "зависимых процедур {} — поиск {} мс, рёбра {} мс",
        dependents.len(),
        found.as_millis(),
        (t.elapsed() - found).as_millis()
    );
    resolve_and_prune_batch_edges(&tx)?;
    drop_batch_scope(&tx)?;
    tx.commit()?;
    Ok(false)
}

/// Файлы пачки на других языках, у которых есть или были вызовы и функции. Полный
/// проход кладёт в граф вызовы всех языков, поэтому и правка такого файла в проекте 1С
/// обязана обновить его рёбра.
fn other_code_files(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    changed: &[std::path::PathBuf],
    deleted: &[std::path::PathBuf],
) -> Result<Vec<String>> {
    let mut has_code = conn.prepare(
        "SELECT EXISTS (SELECT 1 FROM direct_edge_files WHERE repo = ?1 AND source_file = ?2) \
             OR EXISTS (SELECT 1 FROM files f JOIN calls c ON c.file_id = f.id WHERE f.path = ?2) \
             OR EXISTS (SELECT 1 FROM files f JOIN functions p ON p.file_id = f.id WHERE f.path = ?2)",
    )?;
    let mut out = BTreeSet::new();
    for p in changed.iter().chain(deleted) {
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if is_bsl_module(p) || ["xml", "mdo"].iter().any(|x| ext.eq_ignore_ascii_case(x)) {
            continue;
        }
        let rel = rel_path(repo_root, p);
        if has_code.query_row(params![REPO_DEFAULT, &rel], |r| r.get(0))? {
            out.insert(rel);
        }
    }
    Ok(out.into_iter().collect())
}

/// Имена модулей (`metadata_modules.full_name`) по путям `.bsl`.
pub(crate) fn module_names(
    conn: &rusqlite::Connection,
    paths: &[String],
) -> Result<HashSet<String>> {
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
           AND (instr(d.callee, '.') = 0 OR d.callee GLOB '[ЭэTt][тТhH][оОаАiI]*.*')",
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

/// Инкрементально обновить extras для файлов одного watcher-батча.
///
/// Маршрутизация по типу файла:
///   * `.bsl` → slice-rebuild слоя `direct` из `calls` (без чтения файлов);
///   * `Configuration.xml` → состав перечня объектов;
///   * объектный XML (в `OBJECT_FOLDERS`) → per-object `data_links` +
///     структура (только этот объект), а также идентификаторы его модулей и
///     слова процедур, если сменился синоним (#164);
///   * описание формы (`Forms/<Имя>.xml`) → идентификатор её модуля;
///   * `Form.xml` → per-form строка + slice-rebuild слоя `form_event`;
///   * `EventSubscriptions/*.xml` → per-sub строка + slice-rebuild слоя
///     `subscription`.
///
/// Изменение `ConfigDumpInfo.xml` (опись выгрузки) = триггер сверки состава
/// объектов области (Фаза 3): `reconcile_area` точечно diff-ит реестр
/// `config_manifest` и сверяет с диском ТОЛЬКО пропавшие объекты. Добавленные и изменённые объекты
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
        ExtrasResume::forget(storage.conn())?;
        return run_edt_incremental(repo_root, &edt_srcs, storage, changed, deleted);
    }
    if deleted
        .iter()
        .any(|path| super::edt_forms::marker_root(path).is_some())
    {
        return super::run_index_extras(repo_root, storage);
    }
    if changed
        .iter()
        .chain(deleted)
        .any(|p| is_layer_input(p) || p.ends_with("Form.json"))
    {
        ExtrasResume::forget(storage.conn())?;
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
    // Описания форм (`<Объект>/Forms/<Имя>.xml`): в них идентификатор модуля.
    let mut form_descriptors: Vec<&std::path::PathBuf> = Vec::new();
    let mut listing_dirty = false;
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
        if is_bsl_module(p) {
            bsl_paths.push(p);
            if is_form_content_xml(p) {
                form_xmls.push(p);
            }
        } else if fname == "ConfigDumpInfo.xml" {
            // Опись выгрузки области — триггер сверки реестра config_manifest
            // (Фаза 3). Область = каталог описи (рядом с Configuration.xml).
            // Состав перечня ведёт Configuration.xml (ветка ниже), опись — реестр
            // и версии. Дедуп областей батча.
            if let Some(area_root) = p.parent() {
                let ar = area_root.to_path_buf();
                if !dump_info_areas.contains(&ar) {
                    dump_info_areas.push(ar);
                }
            }
        } else if fname == "Configuration.xml" || is_marker_file(fname) {
            // Признак внешней обработки решает, область ли папка со своим
            // `Configuration.xml`: появился или исчез — состав областей другой.
            listing_dirty = true;
        } else if is_form_content_xml(p) {
            form_xmls.push(p);
        } else if ext == "xml"
            && p.parent()
                .and_then(|d| d.file_name())
                .and_then(|s| s.to_str())
                == Some("Forms")
        {
            form_descriptors.push(p);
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

    let conn = storage.conn();
    // Модули, чьи вызовы и адреса пересчитываются в конце: изменившиеся `.bsl` и
    // те, у кого правка XML сменила строку в перечне модулей.
    let mut modules: Vec<String> = bsl_paths.iter().map(|p| rel_path(repo_root, p)).collect();
    let other_code = other_code_files(repo_root, conn, changed, deleted)?;
    modules.extend(other_code.iter().cloned());
    let mut before = ModulesBefore::load(conn, &modules)?;
    // Формы, у которых пересобираются рёбра обработчиков.
    let mut touched_forms: BTreeSet<(String, String)> = BTreeSet::new();
    // Модули с новой строкой перечня и модули, чьи слова зависят от синонима.
    let mut rows_changed: BTreeSet<String> = BTreeSet::new();
    let mut renamed: BTreeSet<String> = BTreeSet::new();
    // sub_config_roots (обход дерева repo) считаем ОДИН раз на пачку и прокидываем
    // в пофайловые функции — иначе каждая пере-сборка объекта делала бы свой обход
    // (до трёх на объект). Ленивое: только когда есть объектные/описные события,
    // иначе пачка «только .bsl» не платила бы за лишний обход дерева.
    let need_roots = !dump_info_areas.is_empty()
        || listing_dirty
        || !all_object_xmls.is_empty()
        || !object_xmls.is_empty()
        || !form_xmls.is_empty()
        || !template_xmls.is_empty()
        || !dcs_contents.is_empty();
    let roots: Vec<std::path::PathBuf> = if need_roots {
        sub_config_roots(repo_root)
    } else {
        Vec::new()
    };
    if listing_dirty && super::config_roots_changed(repo_root, conn, &roots) {
        tracing::info!("состав областей выгрузки изменился — надстройка пересобирается целиком");
        return super::run_index_extras(repo_root, storage);
    }
    // Фаза 3: сверка затронутых областей по свежей описи вместо квадратичного
    // полного пересбора метаданного слоя. Каждая область → точечный diff реестра
    // config_manifest; индексные действия — ТОЛЬКО на удалении объектов.
    // Добавление и изменение объектов приезжает своим ходом через пофайловые
    // ветки ниже (refresh_object_row / update_*_for_*). reconcile_area ведёт собственные транзакции, поэтому
    // безопасен до пофайловых веток; home объекта читается ДО их правок.
    // Этапы называются так же, как при полной переиндексации: тот же слой —
    // то же имя, только объём работы другой. Время копится по имени, потому что
    // здесь слои обновляются пофайлово, а не одним проходом.
    let started = std::time::Instant::now();
    for area_root in &dump_info_areas {
        match reconcile_area(repo_root, conn, &roots, area_root) {
            Ok(s) => {
                tracing::info!(
                    "reconcile_area {}: +{} ~{} -{} (объектов удалено {}, пере-собрано {})",
                    area_root.display(),
                    s.added,
                    s.updated,
                    s.removed,
                    s.deleted_objects,
                    s.remerged_objects,
                );
                touched_forms.extend(s.touched_forms);
                rows_changed.extend(s.touched_modules);
                before.names.extend(s.module_names);
            }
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
    // Состав перечня — до самих объектов: описание, пришедшее в этой же пачке,
    // должно застать объект уже заведённым.
    let listed = ListedObjects::new(&roots);
    let mut versions = VersionCache::new();
    let mut listed_now: Vec<std::path::PathBuf> = Vec::new();
    if listing_dirty {
        let t = std::time::Instant::now();
        listed_now = sync_listed_objects(repo_root, conn, &roots, &listed)?;
        for p in &listed_now {
            renamed.extend(all_modules(repo_root, conn, &roots, p)?);
        }
        code_index_core::logging::stage_add("объекты", t.elapsed());
    }
    // Точечно перечень/синоним/владелец по каждому изменённому объекту.
    for p in &all_object_xmls {
        let t = std::time::Instant::now();
        match refresh_object_row(repo_root, conn, &roots, &listed, p, false) {
            Ok(true) => renamed.extend(all_modules(repo_root, conn, &roots, p)?),
            Ok(false) => {}
            Err(e) => tracing::warn!("refresh_object_row {}: {}", p.display(), e),
        }
        code_index_core::logging::stage_add("объекты", t.elapsed());
        let t = std::time::Instant::now();
        let own = own_modules(repo_root, conn, &roots, p)?;
        before.names.extend(module_names(conn, &own)?);
        rows_changed.extend(refresh_module_rows(repo_root, conn, &own, &mut versions)?);
        code_index_core::logging::stage_add("модули", t.elapsed());
    }
    for p in &form_descriptors {
        let t = std::time::Instant::now();
        let own = modules_under(conn, &rel_path(repo_root, &p.with_extension("")))?;
        rows_changed.extend(refresh_module_rows(repo_root, conn, &own, &mut versions)?);
        code_index_core::logging::stage_add("модули", t.elapsed());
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
        touched_forms.extend(decode_form_path(repo_root, p));
        code_index_core::logging::stage_add("формы", t.elapsed());
    }
    for p in &template_xmls {
        let t = std::time::Instant::now();
        update_object_template_for_file(repo_root, conn, &roots, p)?;
        code_index_core::logging::stage_add("макеты", t.elapsed());
    }
    for p in &dcs_contents {
        let t = std::time::Instant::now();
        if let Err(e) = update_config_template_content(repo_root, conn, &roots, p) {
            tracing::warn!("dcs {}: {}", p.display(), e);
        }
        code_index_core::logging::stage_add("схемы компоновки", t.elapsed());
    }
    // Общий макет — объект верхнего уровня: от его строки в перечне зависит, есть
    // ли у схемы владелец.
    for p in all_object_xmls.iter().copied().chain(&listed_now) {
        if let (Some(("CommonTemplate", _)), Some(name)) = (
            object_full_name_any(p),
            p.file_stem().and_then(|s| s.to_str()),
        ) {
            if let Err(e) = update_dcs_for_common_template(repo_root, conn, &roots, name) {
                tracing::warn!("dcs {}: {}", p.display(), e);
            }
        }
    }
    for p in &sub_xmls {
        let t = std::time::Instant::now();
        update_event_subscription_for_file(repo_root, conn, p)?;
        code_index_core::logging::stage_add("подписки", t.elapsed());
    }
    // Внешние обработки собираются целыми папками, вместе с тёзками (#202).
    let external_areas = externals_touched(repo_root, conn, changed, deleted)?;
    if !external_areas.is_empty() {
        let t = std::time::Instant::now();
        let change = refresh_externals(repo_root, conn, external_areas)?;
        touched_forms.extend(change.forms);
        rows_changed.extend(change.modules);
        before.names.extend(change.module_names);
        code_index_core::logging::stage_add("внешние обработки", t.elapsed());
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
    if !bsl_paths.is_empty() || !rows_changed.is_empty() {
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
    for path in &other_code {
        update_call_graph_direct_for_file(repo_root, conn, &repo_root.join(path))?;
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
    let in_batch: HashSet<&String> = modules.iter().collect();
    // Синоним объекта входит в слова процедур всех его модулей.
    for module in renamed.iter().filter(|m| !in_batch.contains(m)) {
        update_procedure_terms_for_file(repo_root, conn, &repo_root.join(module))?;
    }
    // Сменился вид формы внешней обработки: `ЭтотОбъект` в ней — другой объект.
    rows_changed.extend(refresh_form_kinds(
        repo_root,
        conn,
        changed.iter().chain(deleted),
    )?);
    // Строка модуля сменилась без правки `.bsl`: его собственные вызовы тоже
    // пересчитываются, для расширения важен модуль основы.
    let by_xml: Vec<String> = rows_changed
        .iter()
        .filter(|m| !in_batch.contains(m))
        .cloned()
        .collect();
    for module in &by_xml {
        update_call_graph_direct_for_file(repo_root, conn, &repo_root.join(module))?;
    }
    before.merge(ModulesBefore::load(conn, &by_xml)?);
    modules.extend(by_xml);
    let mut rebuilt = false;
    let rescoped = refresh_closed_modules(repo_root, conn, changed.iter().chain(deleted))?;
    if !modules.is_empty() || !rescoped.is_empty() {
        rebuilt = refresh_batch_call_graph(conn, &modules, &before, &rescoped)?;
    }
    if !rebuilt {
        // Слой extension_override зависит от functions.override_* (обновляется
        // core-индексатором при правке .bsl) — полный пересбор дёшев (один SELECT).
        if !modules.is_empty() {
            rebuild_call_graph_extension_override(conn)?;
        }
        // Обработчики форм и подписок лежат в модулях: появилась или исчезла
        // процедура — меняется адрес ребра, даже если описание не трогали (#163).
        let mut procs_changed = modules_with_changed_procs(conn, &modules, &before)?;
        procs_changed.extend(rows_changed);
        for module in &procs_changed {
            touched_forms.extend(form_of_module(Path::new(module)));
            touched_forms.extend(external_form_of_module(conn, module)?);
        }
        refresh_form_event_edges(conn, &touched_forms)?;
        if !sub_xmls.is_empty()
            || procs_changed
                .iter()
                .any(|m| common_module_name(m).is_some())
        {
            rebuild_call_graph_subscription(conn)?;
        }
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
    /// Формы `(владелец, имя)`, чьи рёбра в графе надо пересобрать.
    pub(crate) touched_forms: std::collections::BTreeSet<(String, String)>,
    /// Модули, у которых сменилась строка перечня: от неё зависят адреса вызовов.
    pub(crate) touched_modules: std::collections::BTreeSet<String>,
    /// Имена модулей сверенных объектов до сверки.
    pub(crate) module_names: std::collections::BTreeSet<String>,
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

/// Сверка ОДНОЙ области: свежая опись `ConfigDumpInfo.xml` ↔ строки этой области
/// в реестре. Появились/изменились → правим реестр и версии модулей (объектные
/// файлы приедут своим ходом через пофайловую обработку). Пропали → приводим
/// реестр к свежему виду, а по индексу действуем ТОЛЬКО для пропавших ОБЪЕКТОВ:
/// [`resync_object`] сверяет их строки с файлами на диске, а остаётся ли объект в
/// перечне, решает `Configuration.xml`, как в полном проходе. Пропавшие
/// под-элементы — только реестр (их объект-владелец чинит своя пофайловая
/// обработка, Вариант А).
pub(crate) fn reconcile_area(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[std::path::PathBuf],
    area_root: &Path,
) -> Result<ReconcileStats> {
    let area = compute_extension_name(repo_root, area_root);
    let stamp = dump_info_stamp(area_root);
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
    // Опись и состав читаются один раз на все пропавшие объекты.
    let mut versions = VersionCache::new();
    let listed = ListedObjects::new(roots);

    // 1) Пропавшие строки — индексные действия только для объектов. Они ведут
    //    собственные транзакции, поэтому идут ДО синхронизации реестра (шаг 2).
    for full_name in old.keys() {
        if fresh.contains_key(full_name) {
            continue;
        }
        stats.removed += 1;
        if let Some((meta_type, name, _)) = lookup_object_meta(conn, full_name) {
            let kept = resync_object(
                repo_root,
                conn,
                roots,
                &listed,
                full_name,
                &meta_type,
                &name,
                &mut versions,
                &mut stats,
            )?;
            if kept {
                stats.remerged_objects += 1;
            } else {
                stats.deleted_objects += 1;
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
    sync_module_versions(repo_root, conn, area_root)?;
    save_dump_info_stamp(conn, repo_root, area_root, stamp)?;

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
        if let Ok(content) = module_text(bsl_path) {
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
/// (или просто снести, если файл удалён). LLM-строки живых процедур не трогаются,
/// а о процедурах, которых в индексе больше нет, уходят вместе со своими (#195).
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
         WHERE repo = ?1 AND proc_key >= ?2 AND proc_key < ?3 \
           AND (signature LIKE 'mech:%' OR NOT EXISTS ( \
                SELECT 1 FROM functions f JOIN files fl ON fl.id = f.file_id \
                WHERE fl.path = ?4 AND f.name = substr(proc_key, length(?2) + 1)))",
        params![REPO_DEFAULT, &pk_lo, &pk_hi, &rel],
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
            let lines: Vec<String> = module_text(bsl_path)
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
    Some((folder.to_string(), stem.nfc().collect()))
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
    Some(role.nfc().collect())
}

/// Тот же файл во всех проектах EDT, основа первой (#201). Объект, который есть в
/// основе и в расширении, полный проход собирает из всех описаний, и точечное
/// обновление обязано делать то же. Файла в каком-то из проектов может не быть.
fn edt_copies(srcs: &[std::path::PathBuf], path: &Path) -> Vec<std::path::PathBuf> {
    // Проекты бывают вложены: свой — самый глубокий из содержащих файл.
    let relative = srcs
        .iter()
        .filter_map(|src| path.strip_prefix(src).ok())
        .min_by_key(|rel| rel.components().count());
    match relative {
        Some(rel) => srcs.iter().map(|src| src.join(rel)).collect(),
        None => vec![path.to_path_buf()],
    }
}

/// Завести/обновить один объект EDT по его `.mdo` во всех проектах: строка
/// перечня, структура, связи данных (объектные и конфигурационные), подписка на
/// событие, паспорта макетов. Правила слияния — как у полного прохода: строка
/// перечня, макет и подписка берутся из первого проекта, где они есть, связи — из
/// всех. `repo_root` нужен паспортам макетов — путь их содержимого пишется
/// относительно корня репозитория.
fn upsert_edt_object(
    repo_root: &Path,
    srcs: &[std::path::PathBuf],
    conn: &rusqlite::Connection,
    mdo_path: &Path,
    obj_name: &str,
) -> Result<()> {
    use crate::xml::edt_mdo;

    let primary = srcs.first().map(std::path::PathBuf::as_path);
    let mut copies = Vec::new();
    for path in edt_copies(srcs, mdo_path) {
        if !path.is_file() {
            continue;
        }
        let content = match crate::xml::read_text(&path) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("edt upsert read {}: {}", path.display(), e);
                if path == mdo_path {
                    return Ok(());
                }
                continue;
            }
        };
        // Описание оборвано: полный проход такого объекта не заводит (#176).
        if let Some(header) = edt_mdo::parse_mdo_header_labels(&content) {
            copies.push((path, content, header));
        }
    }
    let Some((_, content, (meta_type, _, synonym, labels))) = copies.first() else {
        return match edt_object_from_mdo(mdo_path) {
            Some((folder, _)) => {
                delete_edt_object(repo_root, conn, primary, mdo_path, &folder, obj_name)
            }
            None => Ok(()),
        };
    };
    let synonyms = synonyms_json(labels);
    let Some(full_name) = edt_full_name(primary, mdo_path, meta_type, obj_name) else {
        return Ok(());
    };
    let attributes_json = match edt_mdo::parse_mdo_structure_xml(content) {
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
            meta_type,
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
    let mut schemas = Vec::new();
    for (path, content, _) in &copies {
        let Some(obj_dir) = path.parent() else {
            continue;
        };
        for t in edt_mdo::parse_mdo_templates(content) {
            let row = template_row_from_edt(repo_root, &full_name, obj_dir, &t);
            let (inserted, _) = insert_template_row(conn, &row)?;
            if inserted > 0 && t.template_type == "DataCompositionSchema" {
                schemas.push((obj_dir, t));
            }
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
        for (path, content, _) in &copies {
            match edt_mdo::parse_mdo_datalinks_xml(content) {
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
                Err(e) => tracing::warn!("edt data_links {}: {}", path.display(), e),
            }
            for (kind, to_object, from_path, is_composite, is_universal) in
                edt_mdo::parse_mdo_config_refs(meta_type, content)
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
    }

    // Схемы компоновки макетов объекта пересобираются ПОСЛЕ связей данных, и
    // это обязательно: блок выше сносит ВСЕ рёбра объекта (`from_object = ?`)
    // и унёс бы вместе с ними только что записанные рёбра `dcs_query`.
    // Пересобираем сразу, не дожидаясь полного прохода: иначе после правки
    // `.mdo` строк схемы в индексе не было бы вовсе.
    for (obj_dir, t) in &schemas {
        let dir = obj_dir.join("Templates").join(&t.name);
        let Some(abs) = template_content_in_dir(&dir, Some(&t.template_type)) else {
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

    if meta_type == "EventSubscription" {
        conn.execute(
            "DELETE FROM event_subscriptions WHERE repo = ? AND name = ?",
            params![REPO_DEFAULT, obj_name],
        )?;
        for (path, content, _) in &copies {
            if let Some(sub) = edt_mdo::parse_mdo_event_subscription(content) {
                insert_edt_subscription(repo_root, conn, path, &sub)?;
            }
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
    // Права роли лежат в своём файле, и ведёт их событие `Rights.rights`: полный
    // проход читает его и без описания роли (#176).
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Обновить права одной роли EDT по её `Rights.rights` (или убрать, если файл
/// исчез). Точечно: пересборка всей таблицы прав тут не нужна.
fn update_edt_role_rights(
    repo_root: &Path,
    srcs: &[std::path::PathBuf],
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
    // Права роли полный проход собирает из всех проектов (#201).
    for path in edt_copies(srcs, rights_path) {
        if !path.is_file() {
            continue;
        }
        let source = rel_path(repo_root, &path);
        match crate::xml::metadata_refs::parse_role_access_file(&path) {
            Ok(Some(access)) => {
                insert_role_access(conn, &role_name, access, &source)?;
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("edt role_rights {}: {}", path.display(), e);
                let message = format!("файл прав не прочитан: {}", e.root_cause());
                set_parse_issue(conn, &source, ISSUE_RIGHTS, &role_name, Some(&message))?;
            }
        }
    }
    backfill_role_right_keys(conn)?;
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Обновить паспорт одного макета EDT по файлу его содержимого (или убрать
/// паспорт, если файл исчез), а у схемы компоновки — и её строки `dcs_*`.
///
/// Описание макета живёт в `.mdo` объекта-владельца, поэтому читаем его и берём
/// имя/вид оттуда. Объект есть в нескольких проектах — макет берётся из первого,
/// который его описывает, как у полного прохода (#201). Объект удалён — паспорта
/// уже снял `delete_edt_object`, здесь делать нечего.
fn update_edt_template_for_file(
    repo_root: &Path,
    srcs: &[std::path::PathBuf],
    conn: &rusqlite::Connection,
    path: &Path,
) -> Result<()> {
    let name_of = |dir: Option<&Path>| Some(dir?.file_name()?.to_str()?.to_string());
    let template_dir = path.parent();
    let obj_dir = template_dir.and_then(Path::parent).and_then(Path::parent);
    let (Some(template_name), Some(obj_dir), Some(obj_name)) =
        (name_of(template_dir), obj_dir, name_of(obj_dir))
    else {
        return Ok(());
    };
    let mut owner = None;
    let mut row = None;
    for mdo in edt_copies(srcs, &obj_dir.join(format!("{obj_name}.mdo"))) {
        let Some(content) = crate::xml::read_text(&mdo).ok() else {
            continue;
        };
        let (Some((meta_type, ..)), Some(dir)) = (
            crate::xml::edt_mdo::parse_mdo_header(&content),
            mdo.parent(),
        ) else {
            continue;
        };
        let full_name = format!("{meta_type}.{}", obj_name.nfc().collect::<String>());
        // У удалённого файла содержимого паспорт получит причину «нет файла
        // содержимого», у нового — размер и путь.
        row = crate::xml::edt_mdo::parse_mdo_templates(&content)
            .iter()
            .find(|t| t.name == template_name)
            .map(|t| template_row_from_edt(repo_root, &full_name, dir, t));
        owner.get_or_insert(full_name);
        if row.is_some() {
            break;
        }
    }
    let Some(full_name) = owner else {
        return Ok(());
    };
    let template_full = format!("{}.Template.{}", full_name, template_name);

    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM metadata_objects WHERE repo = ? AND meta_type = 'Template' AND full_name = ?",
        params![REPO_DEFAULT, &template_full],
    )?;
    if let Some(row) = &row {
        insert_template_row(conn, row)?;
    }
    crate::schema::backfill_metadata_object_keys(conn)?;
    conn.execute("COMMIT", [])?;
    // Схему ищем там же, где полный проход, — по паспорту. Событие могло прийти
    // от прежнего файла, рядом с которым уже лежит новый.
    match row.as_ref().and_then(|row| row.schema_content()) {
        Some(rel) => update_dcs_content(
            conn,
            &DcsTarget {
                template_full_name: template_full,
                owner_full_name: full_name,
                content_rel: rel.to_string(),
                content_abs: repo_root.join(rel),
            },
        ),
        None => delete_dcs_for_template(conn, &template_full),
    }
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
        return run_edt_batch(repo_root, &[], storage, changed, deleted);
    }
    run_edt_incremental(repo_root, &edt_srcs, storage, changed, deleted)
}

/// Инкремент выгрузки EDT. Объект основного проекта обновляется точечно, вместе с
/// его описаниями в других проектах (#201). Пачка, затронувшая метаданные самих
/// других проектов (#137), пересобирает слой целиком — тем же путём, что полный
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
    if marker_touched
        && (edt_srcs.len() > 1
            || changed.iter().any(|p| !p.starts_with(primary))
            || super::edt_roots_changed(repo_root, storage.conn(), edt_srcs))
    {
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
    run_edt_batch(repo_root, edt_srcs, storage, changed, deleted)
}

fn run_edt_batch(
    repo_root: &Path,
    edt_srcs: &[std::path::PathBuf],
    storage: &mut Storage,
    changed: &[std::path::PathBuf],
    deleted: &[std::path::PathBuf],
) -> Result<()> {
    let primary = edt_srcs.first().map(std::path::PathBuf::as_path);
    let mut bsl_changed: Vec<&std::path::PathBuf> = Vec::new();
    let mut bsl_deleted: Vec<&std::path::PathBuf> = Vec::new();
    let mut objects: Vec<(&std::path::PathBuf, String, String)> = Vec::new();
    let mut removed_objects = Vec::new();
    let mut forms: Vec<&std::path::PathBuf> = Vec::new();
    let mut roles: Vec<&std::path::PathBuf> = Vec::new();
    // Файлы содержимого макетов (`<Тип>/<Объект>/Templates/<Имя>/Template.<ext>`).
    let mut templates: Vec<&std::path::PathBuf> = Vec::new();
    // Содержимое общих макетов (`CommonTemplates/<Имя>/Template.<ext>`).
    let mut common_templates: Vec<&std::path::PathBuf> = Vec::new();

    let classify = |p: &std::path::PathBuf| -> (&'static str, Option<(String, String)>) {
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        // Макет: имя файла содержимого в EDT всегда `Template`, а папка
        // `<Имя>` лежит внутри папки `Templates` объекта. Расширение зависит
        // от вида макета (`.dcs` у схемы компоновки, `.mxlx` у табличного
        // документа, `.txt` у текстового, своё у двоичных данных), так что
        // опознаём по стему, а не по расширению.
        let folder = p
            .parent()
            .and_then(|d| d.parent())
            .and_then(|d| d.file_name())
            .and_then(|s| s.to_str());
        let is_content = p.file_stem().and_then(|s| s.to_str()) == Some("Template");
        if is_content && folder == Some("Templates") {
            ("template", None)
        } else if is_content && folder == Some("CommonTemplates") {
            ("common_template", None)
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
            ("common_template", _) => common_templates.push(p),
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
            ("common_template", _) => common_templates.push(p),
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
    let other_code = other_code_files(repo_root, conn, changed, deleted)?;
    let code_batch: Vec<String> = bsl_batch.iter().chain(&other_code).cloned().collect();
    let mut before = ModulesBefore::load(conn, &code_batch)?;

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
    // Модули, у которых правка `.mdo` сменила строку перечня, и модули, чьи слова
    // зависят от синонима объекта (#164).
    let mut rows_changed: BTreeSet<String> = BTreeSet::new();
    let mut renamed: BTreeSet<String> = BTreeSet::new();
    // Модули объекта во всех проектах: слова их процедур зависят от синонима, а он
    // берётся из первого проекта, где объект описан.
    let modules_of = |path: &Path| -> Result<Vec<String>> {
        let mut own = Vec::new();
        for copy in edt_copies(edt_srcs, path) {
            if let Some(dir) = copy.parent() {
                own.extend(modules_under(conn, &rel_path(repo_root, dir))?);
            }
        }
        Ok(own)
    };
    for (path, folder, name) in removed_objects.iter().filter(|(p, _, _)| in_primary(p)) {
        renamed.extend(modules_of(path)?);
        let removed =
            delete_edt_object(repo_root, conn, primary, path, folder, name).and_then(|()| {
                // В другом проекте объект остался: он собирается оттуда (#201).
                if edt_copies(edt_srcs, path).iter().any(|copy| copy.is_file()) {
                    upsert_edt_object(repo_root, edt_srcs, conn, path, name)?;
                }
                Ok(())
            });
        if let Err(e) = removed {
            tracing::warn!("edt delete {}: {}", path.display(), e);
        }
    }
    let mut mdo_cache = std::collections::HashMap::new();
    for (path, _folder, name) in objects.iter().filter(|(p, _, _)| in_primary(p)) {
        let own = modules_of(path)?;
        let synonym = |conn: &rusqlite::Connection| -> Result<Option<String>> {
            let Some((folder, object)) = edt_object_from_mdo(path) else {
                return Ok(None);
            };
            let Some(kind) = edt_meta_type_by_folder(&folder) else {
                return Ok(None);
            };
            Ok(conn
                .query_row(
                    "SELECT synonym FROM metadata_objects WHERE repo = ?1 AND full_name = ?2",
                    params![REPO_DEFAULT, format!("{kind}.{object}")],
                    |r| r.get(0),
                )
                .optional()?
                .flatten())
        };
        let old = synonym(conn)?;
        if let Err(e) = upsert_edt_object(repo_root, edt_srcs, conn, path, name) {
            tracing::warn!("edt upsert {}: {}", path.display(), e);
        }
        if synonym(conn)? != old {
            renamed.extend(own.iter().cloned());
        }
        for module in own {
            let row = build_module_row_edt(repo_root, &repo_root.join(&module), &mut mdo_cache);
            if replace_module_row(conn, &module, row.as_ref())? {
                rows_changed.insert(module);
            }
        }
    }
    // Формы, у которых пересчитываются рёбра обработчиков, или весь слой.
    let mut touched_forms: BTreeSet<(String, String)> = BTreeSet::new();
    let mut all_forms = false;
    if let Some(src) = primary {
        if changed
            .iter()
            .chain(deleted)
            .any(|p| super::edt_forms::marker_root(p).is_some())
        {
            super::edt_forms::index(&RepoScan::build(repo_root), src, conn)?;
            all_forms = true;
        } else if !forms.is_empty() || !objects.is_empty() || !removed_objects.is_empty() {
            touched_forms = super::edt_forms::update(
                repo_root,
                src,
                conn,
                &forms,
                objects
                    .iter()
                    .chain(&removed_objects)
                    .map(|(p, folder, name)| (p.as_path(), folder.as_str(), name.as_str())),
            )?;
        }
    }
    // Права и макеты полный проход тоже берёт только из проектов: одноимённые из
    // посторонней папки не должны заменить или убрать настоящие.
    for p in roles.iter().filter(|p| in_primary(p)) {
        if let Err(e) = update_edt_role_rights(repo_root, edt_srcs, conn, p) {
            tracing::warn!("edt rights {}: {}", p.display(), e);
        }
    }
    for p in templates.iter().filter(|p| in_primary(p)) {
        if let Err(e) = update_edt_template_for_file(repo_root, edt_srcs, conn, p) {
            tracing::warn!("edt template {}: {}", p.display(), e);
        }
    }

    // Общий макет — сам себе объект: его схему меняет и содержимое, и описание.
    if primary.is_some() {
        let descriptors = objects.iter().chain(&removed_objects);
        let names: BTreeSet<&str> = common_templates
            .iter()
            .filter(|p| in_primary(p))
            .filter_map(|p| p.parent()?.file_name()?.to_str())
            .chain(
                descriptors
                    .filter(|(p, folder, _)| folder == "CommonTemplates" && in_primary(p))
                    .map(|(_, _, name)| name.as_str()),
            )
            .collect();
        for name in names {
            let dirs: Vec<_> = edt_srcs
                .iter()
                .map(|src| src.join("CommonTemplates").join(name))
                .collect();
            if let Err(e) = update_dcs_for_common_template_in(repo_root, conn, &dirs, name) {
                tracing::warn!("edt dcs {}: {}", name, e);
            }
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
        // Полный проход берёт в перечень только модули из проектов.
        if !edt_srcs.is_empty() && !edt_srcs.iter().any(|src| p.starts_with(src)) {
            replace_module_row(conn, &rel_path(repo_root, p), None)?;
            continue;
        }
        if let Err(e) = update_metadata_module_for_file_edt(repo_root, conn, p) {
            tracing::warn!("edt module {}: {}", p.display(), e);
        }
    }
    for p in &bsl_deleted {
        update_call_graph_direct_for_file(repo_root, conn, p)?;
        update_code_usages_for_file(repo_root, conn, p)?;
        update_procedure_terms_for_file(repo_root, conn, p)?;
        let code_path = rel_path(repo_root, p);
        conn.execute(
            "DELETE FROM metadata_modules WHERE repo = ? AND code_path = ?",
            params![REPO_DEFAULT, &code_path],
        )?;
    }

    for path in &other_code {
        update_call_graph_direct_for_file(repo_root, conn, &repo_root.join(path))?;
    }

    let in_batch: HashSet<&String> = bsl_batch.iter().collect();
    for module in renamed.iter().filter(|m| !in_batch.contains(m)) {
        update_procedure_terms_for_file(repo_root, conn, &repo_root.join(module))?;
    }
    // Сменился вид формы внешней обработки: `ЭтотОбъект` в ней — другой объект.
    rows_changed.extend(refresh_form_kinds(
        repo_root,
        conn,
        changed.iter().chain(deleted),
    )?);
    let by_mdo: Vec<String> = rows_changed
        .iter()
        .filter(|m| !in_batch.contains(m))
        .cloned()
        .collect();
    let mut modules = code_batch;
    if !by_mdo.is_empty() {
        for module in &by_mdo {
            update_call_graph_direct_for_file(repo_root, conn, &repo_root.join(module))?;
        }
        before.merge(ModulesBefore::load(conn, &by_mdo)?);
        modules.extend(by_mdo);
    }
    let mut procs_changed = HashSet::new();
    let rescoped = refresh_closed_modules(repo_root, conn, changed.iter().chain(deleted))?;
    if !modules.is_empty() || !rescoped.is_empty() {
        procs_changed = modules_with_changed_procs(conn, &modules, &before)?;
        procs_changed.extend(rows_changed);
        refresh_batch_call_graph(conn, &modules, &before, &rescoped)?;
        rebuild_call_graph_extension_override(conn)?;
    }
    // Весь слой большой конфигурации — больше ста тысяч рёбер и минута работы, поэтому
    // пересчитываются только затронутые формы, как и у выгрузки Конфигуратора.
    if all_forms {
        rebuild_call_graph_form_event(conn)?;
    } else {
        touched_forms.extend(
            procs_changed
                .iter()
                .filter_map(|m| super::edt_forms::form_of_module(Path::new(m))),
        );
        refresh_form_event_edges(conn, &touched_forms)?;
    }
    if !objects.is_empty()
        || !removed_objects.is_empty()
        || procs_changed
            .iter()
            .any(|m| common_module_name(m).is_some())
    {
        rebuild_call_graph_subscription(conn)?;
    }
    if !bsl_changed.is_empty() || !objects.is_empty() || !removed_objects.is_empty() {
        if let Err(e) = maybe_analyze_graph_tables(conn) {
            tracing::warn!("maybe_analyze_graph_tables: {}", e);
        }
    }
    Ok(())
}
