//! Полный сбор слоя метаданных: перечень объектов, связи данных, права
//! ролей, формы, подписки, обращения в коде, механические термы.

use crate::code_usages::extract_code_usages_for_index;
use crate::xml::config_dump_info::{parse_config_dump_info_id_map, parse_config_dump_info_rows};
use crate::xml::configuration::parse_configuration_file;
use crate::xml::edt_mdo::MdoTemplate;
use crate::xml::event_subscriptions::parse_event_subscription_file;
use crate::xml::forms::{parse_form_file, FormHandler};
use crate::xml::metadata_refs::{
    parse_defined_type_targets_file, parse_exchange_plan_content_file,
    parse_functional_option_content_file, parse_functional_option_location_file,
    parse_role_access_file, parse_subsystem_content_file,
};
use crate::xml::object_attributes::{
    parse_object_header_xml, parse_object_header_xml_labels, parse_template_type, synonyms_json,
    ObjectStructure,
};
use anyhow::Result;
use code_index_core::indexer::{
    form_bin::{is_bsl_module, is_form_bin},
    hasher::module_text,
};
use rusqlite::params;
use std::path::Path;
use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

use super::*;

/// Наполнить реестр `config_manifest` строками ConfigDumpInfo.xml всех
/// областей выгрузки (base + каждое расширение). Полный DELETE repo +
/// reinsert — идемпотентно, как остальные фазы слоя метаданных. `area`
/// вычисляется той же `compute_extension_name`, что и
/// `metadata_objects.sub_config` (дом объекта), поэтому Фаза 2 отличит
/// пропажу строки у дома (реальное удаление) от пропажи у заимствователя.
/// Дёшево: читает только текст описей, объектные XML не трогает.
pub(crate) fn index_config_manifest(scan: &RepoScan, conn: &rusqlite::Connection) -> Result<()> {
    let roots = &scan.sub_roots; // base-first

    // Защита от cascade-ошибки (см. index_metadata_objects): закрыть
    // возможную открытую транзакцию предыдущей фазы перед своей.
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM config_manifest WHERE repo = ?",
        params![REPO_DEFAULT],
    )?;
    conn.execute(
        "DELETE FROM index_state WHERE key GLOB ?1 || '*'",
        params![DUMP_INFO_KEY],
    )?;
    let mut stmt = conn.prepare(
        "INSERT OR IGNORE INTO config_manifest (repo, area, full_name, config_version) \
         VALUES (?, ?, ?, ?)",
    )?;
    let mut total = 0usize;
    for sub_root in roots {
        let area = compute_extension_name(&scan.repo_root, sub_root);
        let stamp = dump_info_stamp(sub_root);
        let rows = match parse_config_dump_info_rows(sub_root) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("config_manifest parse {}: {}", sub_root.display(), e);
                continue;
            }
        };
        for (full_name, config_version) in rows {
            stmt.execute(params![REPO_DEFAULT, &area, &full_name, &config_version])?;
            total += 1;
        }
        save_dump_info_stamp(conn, &scan.repo_root, sub_root, stamp)?;
    }
    drop(stmt);
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(format!(
        "{} описи",
        code_index_core::logging::plural(total as u64, "строка", "строки", "строк")
    ));
    tracing::info!(
        "config_manifest: записано {} строк описи из {} областей",
        total,
        roots.len(),
    );
    Ok(())
}

/// Начало ключей `index_state` с отметками прочитанных описей.
const DUMP_INFO_KEY: &str = "dump_info:";

/// Размер и время описи области. Снимать ДО чтения: опись, переписанная во время
/// разбора, должна считаться изменившейся. `None` — описи нет.
pub(crate) fn dump_info_stamp(area_root: &Path) -> Option<String> {
    let meta = std::fs::metadata(area_root.join("ConfigDumpInfo.xml")).ok()?;
    let mtime = meta.modified().ok()?;
    let mtime = mtime.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("{}:{}", meta.len(), mtime.as_nanos()))
}

/// Запомнить, какая опись области учтена в `config_manifest`.
pub(crate) fn save_dump_info_stamp(
    conn: &rusqlite::Connection,
    repo_root: &Path,
    area_root: &Path,
    stamp: Option<String>,
) -> Result<()> {
    let key = format!("{DUMP_INFO_KEY}{}", rel_path(repo_root, area_root));
    match stamp {
        Some(stamp) => conn.execute(
            "INSERT OR REPLACE INTO index_state (key, value) VALUES (?1, ?2)",
            params![key, stamp],
        )?,
        None => conn.execute("DELETE FROM index_state WHERE key = ?1", params![key])?,
    };
    Ok(())
}

/// Описи, которые изменились, появились или исчезли с прошлого прохода. В индекс
/// файлов они не входят, и правку при остановленном демоне больше не видит никто.
pub(crate) fn changed_dump_infos(
    repo_root: &Path,
    conn: &rusqlite::Connection,
) -> Result<Vec<std::path::PathBuf>> {
    let mut known: std::collections::HashMap<String, String> = conn
        .prepare("SELECT key, value FROM index_state WHERE key GLOB ?1 || '*'")?
        .query_map(params![DUMP_INFO_KEY], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut changed = Vec::new();
    for root in sub_config_roots(repo_root) {
        let key = format!("{DUMP_INFO_KEY}{}", rel_path(repo_root, &root));
        if known.remove(&key) != dump_info_stamp(&root) {
            changed.push(root.join("ConfigDumpInfo.xml"));
        }
    }
    changed.extend(known.into_keys().map(|key| {
        let area = &key[DUMP_INFO_KEY.len()..];
        repo_root.join(area).join("ConfigDumpInfo.xml")
    }));
    Ok(changed)
}

/// Общая карта «идентификатор объекта → полное имя» по описям всех областей.
/// Заимствованный объект в составе подсистемы расширения указан идентификатором,
/// а сам объект живёт в базовой конфигурации — поэтому карта общая, а не по
/// одной области. Нечитаемая опись области пропускается с записью в журнал.
pub(crate) fn build_id_map(
    roots: &[std::path::PathBuf],
) -> std::collections::HashMap<String, String> {
    let mut out: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for root in roots {
        match parse_config_dump_info_id_map(root) {
            Ok(m) => out.extend(m),
            Err(e) => tracing::warn!(
                "ConfigDumpInfo {}: {} — идентификаторы области не развернуты",
                root.display(),
                e
            ),
        }
    }
    out
}

pub(crate) fn index_metadata_objects(scan: &RepoScan, conn: &rusqlite::Connection) -> Result<()> {
    // Список Configuration.xml уже собран единым обходом (`scan.rs`) с той же
    // глубиной и в том же порядке, что у прежнего отдельного обхода. Собираем
    // объекты для реестра: base-first порядок гарантирует, что заимствованный
    // объект не перетрёт базовый (INSERT OR IGNORE — первая запись побеждает).
    let config_paths = &scan.config_paths;

    if config_paths.is_empty() {
        return Ok(());
    }

    // Защита от cascade-ошибки: если предыдущая функция оставила
    // открытую транзакцию (например, упала между BEGIN и COMMIT),
    // SQLite ругнётся «cannot start a transaction within a transaction».
    // Идемпотентный ROLLBACK закрывает её без ошибок если она была.
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    // Идемпотентность: при повторном run_index_extras очищаем все
    // прежние объекты репо — иначе при удалении расширения старые
    // записи остались бы навсегда.
    conn.execute(
        "DELETE FROM metadata_objects WHERE repo = ?",
        params![REPO_DEFAULT],
    )?;
    clear_parse_issues(conn, ISSUE_CONFIGURATION, None)?;
    let mut stmt = conn.prepare(
        "INSERT OR IGNORE INTO metadata_objects (repo, full_name, meta_type, name, sub_config) \
         VALUES (?, ?, ?, ?, ?)",
    )?;
    let mut total = 0usize;
    let mut sources: Vec<(String, usize)> = Vec::with_capacity(config_paths.len());
    let mut copies = ObjectCopies::new(&scan.sub_roots);
    for cfg_path in config_paths {
        note_file_damage(
            &scan.repo_root,
            conn,
            cfg_path,
            ISSUE_CONFIGURATION,
            "Configuration",
        )?;
        let objects = match parse_configuration_file(cfg_path) {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!("parse_configuration_file({}): {}", cfg_path.display(), e);
                continue;
            }
        };
        // Владелец объекта: '' для базовой области, путь расширения — для
        // собственного объекта. Объекты базовой области не читаем
        // повторно (владелец заведомо ''), поэтому лишние чтения XML — только
        // у расширений (десятки объектов, не тысячи).
        let cfg_ext_name = cfg_path
            .parent()
            .map(|sub_root| compute_extension_name(&scan.repo_root, sub_root))
            .unwrap_or_default();
        let count_before = total;
        for obj in &objects {
            let sub_config = if cfg_ext_name.is_empty() {
                String::new()
            } else {
                match plural_folder(&obj.meta_type) {
                    Some(folder) => object_sub_config(
                        &scan.repo_root,
                        copies.roots(folder, &obj.name),
                        folder,
                        &obj.name,
                    ),
                    None => String::new(),
                }
            };
            stmt.execute(params![
                REPO_DEFAULT,
                obj.full_name.nfc().collect::<String>(),
                &obj.meta_type,
                obj.name.nfc().collect::<String>(),
                &sub_config,
            ])?;
            total += 1;
        }
        sources.push((cfg_path.display().to_string(), total - count_before));
    }

    // В Configuration.xml перечислены только подсистемы верхнего уровня.
    // Вложенные лежат деревом `Subsystems/<Родитель>/Subsystems/<Ребёнок>.xml`
    // и раньше в реестр не попадали: состав их разбирался, рёбра писались, а
    // сам объект найти было нельзя (get_object_structure отвечал «не найден»).
    let mut nested_subsystems = 0usize;
    for cfg_path in config_paths {
        let root = match cfg_path.parent() {
            Some(p) => p,
            None => continue,
        };
        let sub_dir = root.join("Subsystems");
        if !sub_dir.is_dir() {
            continue;
        }
        // Файлы подсистем уже отобраны обходом (родитель — каталог
        // `Subsystems`); остаётся взять те, что принадлежат ЭТОЙ области.
        for path in scan
            .nested_subsystems
            .iter()
            .filter(|p| p.starts_with(&sub_dir))
        {
            let stem = match path.file_stem().and_then(|s| s.to_str()) {
                Some(s) => s,
                None => continue,
            };
            // Вложенная — под цепочкой родителей (#120): по листовому имени
            // тёзки из разных разделов сливались в одну строку.
            let full_name = match subsystem_full_name(&sub_dir, path) {
                Some(n) => n,
                None => continue,
            };
            // Верхние подсистемы ведёт состав в Configuration.xml, как и остальные
            // объекты: файл убранной из состава объекта не заводит (#176).
            if !full_name.contains(".Subsystem.") {
                continue;
            }
            // Владелец — как у прочих объектов: собственный узел расширения
            // получает путь области, база/заимствованный — ''. Копия основы
            // вставлена раньше (области идут base-first).
            let area = scan
                .sub_root_of(path)
                .map(|root| (root, compute_extension_name(&scan.repo_root, root)));
            let sub_config = match area {
                Some((root, ext))
                    if !ext.is_empty()
                        && crate::xml::read_text(path)
                            .is_ok_and(|c| is_own_extension_object(&scan.repo_root, root, &c)) =>
                {
                    ext
                }
                _ => String::new(),
            };
            nested_subsystems += stmt.execute(params![
                REPO_DEFAULT,
                &full_name,
                "Subsystem",
                stem.nfc().collect::<String>(),
                &sub_config,
            ])?;
        }
    }
    total += nested_subsystems;

    drop(stmt);
    crate::schema::backfill_metadata_object_keys(conn)?;
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        total as u64,
        "объект",
        "объекта",
        "объектов",
    ));
    tracing::info!(
        "metadata_objects: записано {} объектов из {} Configuration.xml (вложенных подсистем {})",
        total,
        config_paths.len(),
        nested_subsystems,
    );
    for (src, n) in sources {
        tracing::debug!("  {} → {} объектов", src, n);
    }
    Ok(())
}

/// Заполнить `data_links` — граф связей данных конфигурации.
///
/// Для каждой sub-config обходит папки объектов со ссылочными реквизитами
/// (`OBJECT_FOLDERS`), открывает корневой XML каждого объекта
/// (`Catalogs/<Имя>.xml`) и через `parse_object_attributes_file` извлекает
/// рёбра «объект → объект» по ссылочным типам реквизитов/измерений.
///
/// Полный пересбор (DELETE+INSERT всего репо) — идемпотентно, как остальной
/// `index_extras`. Объём IO невелик (для УТ ~1900 XML / ~68 МБ, ~1-3 сек),
/// поэтому инкрементальность здесь не нужна.
pub(crate) fn index_data_links(
    scan: &RepoScan,
    harvest: &XmlHarvest,
    conn: &rusqlite::Connection,
) -> Result<()> {
    // Корни sub-config уже найдены единым обходом, base-first.
    let sub_roots = &scan.sub_roots;
    if sub_roots.is_empty() {
        return Ok(());
    }

    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM data_links WHERE repo = ?",
        params![REPO_DEFAULT],
    )?;
    let mut stmt = conn.prepare(
        "INSERT OR IGNORE INTO data_links \
         (repo, from_object, from_path, to_object, link_kind, is_composite, is_universal) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )?;

    let mut total: usize = 0;
    let mut objects: usize = 0;
    for sub_root in sub_roots {
        for (folder, meta_type) in OBJECT_FOLDERS {
            let dir = sub_root.join(folder);
            if !dir.is_dir() {
                continue;
            }
            // Рёбра уже разобраны единым чтением корневых XML (`harvest.rs`);
            // берём объекты этой папки этой области в порядке обхода.
            for obj in harvest.objects.iter().filter(|o| {
                o.structured && o.folder == *folder && o.path.parent() == Some(dir.as_path())
            }) {
                if obj.stem.is_empty() {
                    continue;
                }
                let owner_full = format!("{}.{}", meta_type, obj.stem);
                objects += 1;
                for edge in &obj.edges {
                    stmt.execute(params![
                        REPO_DEFAULT,
                        &owner_full,
                        &edge.from_path,
                        edge.to_object.nfc().collect::<String>(),
                        edge.link_kind,
                        edge.is_composite as i64,
                        edge.is_universal as i64,
                    ])?;
                    total += 1;
                }
            }
        }
    }
    drop(stmt);
    backfill_data_link_keys(conn)?;
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        total as u64,
        "ребро",
        "ребра",
        "рёбер",
    ));
    tracing::info!(
        "data_links: {} рёбер из {} объектов ({} sub-config)",
        total,
        objects,
        sub_roots.len()
    );
    Ok(())
}

/// Виды связей, которые пишет [`index_metadata_refs`]. Их источник — не XML
/// реквизитов объекта, поэтому [`update_data_links_for_object`] их не трогает.
pub(crate) const CONFIG_LINK_KINDS: &[&str] = &[
    "subsystem_content",
    "exchange_plan_content",
    "defined_type_content",
    "functional_option_location",
    "functional_option_content",
];

/// Заполнить рёбра `data_links` КОНФИГУРАЦИОННОГО уровня (этап 3.1):
/// `subsystem_content`, `exchange_plan_content`, `defined_type_content`,
/// `functional_option_location`. Источники — отдельные XML, которые
/// `index_data_links` не читает (Subsystems/**, ExchangePlans/<X>/Ext/Content.xml,
/// DefinedTypes/<X>.xml, FunctionalOptions/<X>.xml).
///
/// Виды связей — [`CONFIG_LINK_KINDS`].
///
/// ВАЖНО: вызывать ПОСЛЕ `index_data_links` — она wipe-ит все рёбра repo и
/// пишет объектные. Эта функция сносит только СВОИ `link_kind` (идемпотентность
/// + корректность инкрементального пути, где `index_data_links` не вызывается).
pub(crate) fn index_metadata_refs(scan: &RepoScan, conn: &rusqlite::Connection) -> Result<()> {
    let roots = &scan.sub_roots;
    if roots.is_empty() {
        return Ok(());
    }

    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    for kind in CONFIG_LINK_KINDS {
        conn.execute(
            "DELETE FROM data_links WHERE repo = ?1 AND link_kind = ?2",
            params![REPO_DEFAULT, kind],
        )?;
    }
    let mut stmt = conn.prepare(
        "INSERT OR IGNORE INTO data_links \
         (repo, from_object, from_path, to_object, link_kind, is_composite, is_universal) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )?;

    let mut total: usize = 0;
    // Карта «идентификатор → имя объекта» из описей выгрузки. Собирается лениво:
    // нужна только если в составе подсистемы встретился идентификатор вместо
    // имени, а это бывает лишь в выгрузках расширений.
    let mut id_map: Option<std::collections::HashMap<String, String>> = None;
    for root in roots {
        // ── Подсистемы: Subsystems/**.xml ──────────────────────────────────
        // Файл-определение подсистемы лежит прямо в папке "Subsystems"
        // (вложенные — в <Parent>/Subsystems/<Child>.xml). Ext/Forms — пропуск.
        let sub_dir = root.join("Subsystems");
        if sub_dir.is_dir() {
            for path in scan
                .nested_subsystems
                .iter()
                .filter(|p| p.starts_with(&sub_dir))
            {
                // Узел — полное имя с цепочкой родителей: у одноимённых
                // подсистем разных разделов собственный состав (#120).
                let from_object = match subsystem_full_name(&sub_dir, path) {
                    Some(n) => n,
                    None => continue,
                };
                match parse_subsystem_content_file(path) {
                    Ok(items) => {
                        for to_object in items {
                            // В выгрузке расширения заимствованный объект в
                            // составе подсистемы указан идентификатором, а не
                            // именем. Разворачиваем его по описи выгрузки;
                            // неразвёрнутый идентификатор — не ребро, а мусор.
                            let to_object = if to_object.contains('.') {
                                to_object
                            } else {
                                let map = id_map.get_or_insert_with(|| build_id_map(roots));
                                match map.get(&to_object) {
                                    Some(name) => name.clone(),
                                    None => {
                                        tracing::debug!(
                                            "subsystem_content {}: идентификатор {} не найден в описи",
                                            from_object,
                                            to_object
                                        );
                                        continue;
                                    }
                                }
                            };
                            stmt.execute(params![
                                REPO_DEFAULT,
                                &from_object,
                                "",
                                &to_object,
                                "subsystem_content",
                                0_i64,
                                0_i64
                            ])?;
                            total += 1;
                        }
                    }
                    Err(e) => tracing::warn!("subsystem_content {}: {}", path.display(), e),
                }
            }
        }

        // ── Планы обмена: ExchangePlans/<Имя>/Ext/Content.xml ───────────────
        let ep_dir = root.join("ExchangePlans");
        if ep_dir.is_dir() {
            for path in scan
                .exchange_content
                .iter()
                .filter(|p| p.starts_with(&ep_dir))
            {
                // <Имя> = папка на два уровня выше (…/<Имя>/Ext/Content.xml).
                let name = path
                    .parent()
                    .and_then(|ext| ext.parent())
                    .and_then(|d| d.file_name())
                    .and_then(|s| s.to_str());
                let name = match name {
                    Some(n) => n,
                    None => continue,
                };
                let from_object = format!("ExchangePlan.{}", name.nfc().collect::<String>());
                match parse_exchange_plan_content_file(path) {
                    Ok(items) => {
                        for to_object in items {
                            stmt.execute(params![
                                REPO_DEFAULT,
                                &from_object,
                                "",
                                &to_object,
                                "exchange_plan_content",
                                0_i64,
                                0_i64
                            ])?;
                            total += 1;
                        }
                    }
                    Err(e) => tracing::warn!("exchange_plan_content {}: {}", path.display(), e),
                }
            }
        }

        // ── Определяемые типы: DefinedTypes/<Имя>.xml ───────────────────────
        let dt_dir = root.join("DefinedTypes");
        if dt_dir.is_dir() {
            for path in scan
                .defined_types
                .iter()
                .filter(|p| p.parent() == Some(dt_dir.as_path()))
            {
                let stem = match path.file_stem().and_then(|s| s.to_str()) {
                    Some(s) => s,
                    None => continue,
                };
                let from_object = format!("DefinedType.{}", stem.nfc().collect::<String>());
                match parse_defined_type_targets_file(path) {
                    Ok(targets) => {
                        let is_composite = targets.len() > 1;
                        for (to_object, is_universal) in targets {
                            stmt.execute(params![
                                REPO_DEFAULT,
                                &from_object,
                                "",
                                &to_object,
                                "defined_type_content",
                                is_composite as i64,
                                is_universal as i64
                            ])?;
                            total += 1;
                        }
                    }
                    Err(e) => tracing::warn!("defined_type_content {}: {}", path.display(), e),
                }
            }
        }

        // ── Функциональные опции: FunctionalOptions/<Имя>.xml (<Location>) ──
        let fo_dir = root.join("FunctionalOptions");
        if fo_dir.is_dir() {
            for path in scan
                .functional_options
                .iter()
                .filter(|p| p.parent() == Some(fo_dir.as_path()))
            {
                let stem = match path.file_stem().and_then(|s| s.to_str()) {
                    Some(s) => s,
                    None => continue,
                };
                let from_object = format!("FunctionalOption.{}", stem.nfc().collect::<String>());
                match parse_functional_option_location_file(path) {
                    Ok(Some((to_object, raw_location))) => {
                        stmt.execute(params![
                            REPO_DEFAULT,
                            &from_object,
                            &raw_location,
                            &to_object,
                            "functional_option_location",
                            0_i64,
                            0_i64
                        ])?;
                        total += 1;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!("functional_option_location {}: {}", path.display(), e)
                    }
                }
                // W1: состав опции (<Content>) → рёбра functional_option_content
                // (ФО → включаемый объект/реквизит).
                match parse_functional_option_content_file(path) {
                    Ok(items) => {
                        for to_object in items {
                            stmt.execute(params![
                                REPO_DEFAULT,
                                &from_object,
                                "",
                                &to_object,
                                "functional_option_content",
                                0_i64,
                                0_i64
                            ])?;
                            total += 1;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("functional_option_content {}: {}", path.display(), e)
                    }
                }
            }
        }
    }
    drop(stmt);
    backfill_data_link_keys(conn)?;
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        total as u64,
        "ребро",
        "ребра",
        "рёбер",
    ));
    tracing::info!(
        "data_links(config-level): {} рёбер ({} sub-config)",
        total,
        roots.len()
    );
    Ok(())
}

/// Заполнить `role_rights` из `Roles/<Имя>/Ext/Rights.xml` по всем sub-config.
/// Полный wipe+rebuild одной таблицы — идемпотентно. Хранятся только granted-
/// права (`<value>true</value>`). Имя роли = папка на два уровня выше Rights.xml.
pub(crate) fn index_role_rights(scan: &RepoScan, conn: &rusqlite::Connection) -> Result<()> {
    let roots = &scan.sub_roots;
    if roots.is_empty() {
        return Ok(());
    }

    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    clear_role_rights(conn, None)?;

    let mut total: usize = 0;
    let mut roles: usize = 0;
    for root in roots {
        let roles_dir = root.join("Roles");
        if !roles_dir.is_dir() {
            continue;
        }
        // Файлы `Rights.xml` отобраны обходом; берём принадлежащие этой области.
        for path in scan
            .rights_files
            .iter()
            .filter(|p| p.starts_with(&roles_dir))
        {
            let role_name = path
                .parent()
                .and_then(|ext| ext.parent())
                .and_then(|d| d.file_name())
                .and_then(|s| s.to_str());
            let role_name: String = match role_name {
                Some(n) => n.nfc().collect(),
                None => continue,
            };
            let source = rel_path(&scan.repo_root, path);
            match parse_role_access_file(path) {
                Ok(Some(access)) => {
                    roles += 1;
                    total += insert_role_access(conn, &role_name, access, &source)?;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("role_rights {}: {}", path.display(), e);
                    let message = format!("файл прав не прочитан: {}", e.root_cause());
                    set_parse_issue(conn, &source, ISSUE_RIGHTS, &role_name, Some(&message))?;
                }
            }
        }
    }
    backfill_role_right_keys(conn)?;
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        total as u64,
        "право",
        "права",
        "прав",
    ));
    tracing::info!(
        "role_rights: {} прав из {} ролей ({} sub-config)",
        total,
        roles,
        roots.len()
    );
    Ok(())
}

/// Заполнить `metadata_code_usages` (этап 3.2): обратный индекс использований
/// объектов МД в коде. Проходит ВСЕ `.bsl` репо, извлекает обращения лёгким
/// regex-слоем (`extract_code_usages`). Полный пересбор (DELETE по repo +
/// INSERT) — идемпотентно. Чтение .bsl с диска (как core-индексатор); файлы не
/// в UTF-8 пропускаются.
pub(crate) fn index_metadata_code_usages(
    repo_root: &Path,
    conn: &rusqlite::Connection,
) -> Result<()> {
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM metadata_code_usages WHERE repo = ?",
        params![REPO_DEFAULT],
    )?;
    let mut stmt = conn.prepare(
        "INSERT INTO metadata_code_usages \
         (repo, object_ref, object_ref_key, member_path, usage_kind, file_path, line) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )?;

    // Файлы независимы: чтение и regex-разбор (CPU) — параллельно, вставка —
    // серийно. На 13 тыс. модулей это убирает десятки секунд с пути
    // восстановления после обрыва (когда parse-collector уже не поможет).
    use rayon::prelude::*;
    let filter = DirFilter::load(repo_root);
    let bsl_paths: Vec<std::path::PathBuf> = WalkDir::new(repo_root)
        .into_iter()
        .filter_entry(|e| filter.allows(e))
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && is_bsl_module(e.path()))
        .map(|e| e.path().to_path_buf())
        .collect();

    let parsed: Vec<(String, Vec<crate::code_usages::CodeUsage>)> = bsl_paths
        .par_iter()
        .filter_map(|path| {
            let content = module_text(path).ok()?; // не UTF-8 — пропуск
            let rel = rel_path(repo_root, path);
            let owner_ref = crate::code_usages::owner_ref_from_path(&rel);
            let usages = extract_code_usages_for_index(&content, owner_ref.as_deref());
            if usages.is_empty() {
                None
            } else {
                Some((rel, usages))
            }
        })
        .collect();

    let mut total: usize = 0;
    let mut files: usize = 0;
    for (rel, usages) in &parsed {
        files += 1;
        for u in usages {
            stmt.execute(params![
                REPO_DEFAULT,
                &u.object_ref,
                &u.object_ref_key,
                &u.member_path,
                u.usage_kind,
                rel,
                u.line as i64,
            ])?;
            total += 1;
        }
    }
    drop(stmt);
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        total as u64,
        "обращение",
        "обращения",
        "обращений",
    ));
    tracing::info!(
        "metadata_code_usages: {} обращений из {} .bsl",
        total,
        files
    );
    Ok(())
}

/// Собрать обращения к объектам МД из XML-выгрузки (формы, схемы, стили,
/// объектные XML): формы `CommonPicture.X` и `style:X`. Возвращает пары
/// (путь относительно корня репо, обращения файла). Разбор независимых файлов
/// — параллельно; `ConfigDumpInfo.xml` (опись состава, перечень ИМЁН объектов)
/// пропускается — иначе каждый объект-картинка «нашёлся» бы сам на себя.
///
/// Файлы НЕ предфильтруются по имени каталога (F6): сканируются ВСЕ `.xml`
/// выгрузки, потому что ссылки `style:X`/`CommonPicture.X` лежат не только в
/// формах, а предфильтр молча теряет часть ссылок и превращает используемые
/// объекты в ложных «мёртвых».
///
/// РАЗМЕР ВЫБОРКИ ЗАМЕРА (prod3): ≈20 549 файлов `.xml`, из них ≈11 174 строки
/// со ссылками `common_picture`/`style_item` — это база сравнения для чисел
/// потерь ниже (потери считаны на ней же).
///
/// Полный список рассмотренных предфильтров с потерями (числа — строки со
/// ссылками, которые предфильтр исключил бы; замер инвариантщика):
///
///   * `Ext + верхнеуровневые объектные XML` — 766 строк;
///   * `Forms|Ext|Templates` — 957 строк в 136 файлах;
///   * `Forms|Templates` — 1 553 строки;
///   * только `Forms` — 3 936 строк.
///
/// Даже «самый полный» вариант (`Ext` + объектные XML верхнего уровня) терял
/// 766 строк, поэтому цена сканирования всех `.xml` (несколько тысяч файлов,
/// разбор построчный) принята меньшей, чем цена молчаливой потери ссылок.
/// КРИТЕРИЙ ПЕРЕСМОТРА решения: предфильтр можно вводить только при
/// одновременном выполнении двух условий — (1) потери на замеренной выгрузке
/// падают ниже порога (например < 100 строк при ≈11 174 строках со ссылками) и
/// (2) покрытие подтверждено СРАВНЕНИЕМ МНОЖЕСТВ (какие именно пары
/// «файл → ссылка» теряются, а не только их счёт), — иначе остаётся полный
/// обход всех `.xml`.
/// Пересчёт потерь (воспроизведение замера): внешним проходом по файлам
/// выгрузки вызвать [`crate::code_usages::extract_xml_usages`] на каждом `.xml`,
/// попавшем и не попавшем под фильтр, и сравнить число полученных обращений
/// `common_picture`/`style_item`.
pub(crate) fn collect_xml_usages(
    repo_root: &Path,
) -> Vec<(String, Vec<crate::code_usages::CodeUsage>)> {
    use rayon::prelude::*;
    let filter = DirFilter::load(repo_root);
    let xml_paths: Vec<std::path::PathBuf> = WalkDir::new(repo_root)
        .into_iter()
        .filter_entry(|e| filter.allows(e))
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_type().is_file()
                && e.file_name().to_str() != Some("ConfigDumpInfo.xml")
                && e.path()
                    .extension()
                    .and_then(|x| x.to_str())
                    .map(|x| x.eq_ignore_ascii_case("xml"))
                    == Some(true)
        })
        .map(|e| e.path().to_path_buf())
        .collect();

    xml_paths
        .par_iter()
        .filter_map(|path| {
            let content = crate::xml::read_text(path).ok()?; // не UTF-8 — пропуск
            let usages = crate::code_usages::extract_xml_usages(&content);
            if usages.is_empty() {
                None
            } else {
                Some((rel_path(repo_root, path), usages))
            }
        })
        .collect()
}

/// Наполнить `metadata_code_usages` обращениями из XML-выгрузки. Идемпотентно:
/// сносит прежние XML-строки репо (`file_path LIKE '%.xml'`) и пишет заново.
/// .bsl-строки НЕ трогает: их наполняет либо `index_metadata_code_usages`, либо
/// parse-collector (полный путь bsl-indexer) — оба идут ДО этой фазы.
pub(crate) fn index_metadata_xml_usages(
    repo_root: &Path,
    conn: &rusqlite::Connection,
) -> Result<()> {
    let parsed = collect_xml_usages(repo_root);

    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    // lower() в SQLite кириллицу не берёт, но расширение `.xml` — ASCII,
    // поэтому суффикс сворачивается корректно (путь целиком не портится).
    conn.execute(
        "DELETE FROM metadata_code_usages WHERE repo = ?1 AND lower(file_path) LIKE '%.xml'",
        params![REPO_DEFAULT],
    )?;
    let mut stmt = conn.prepare(
        "INSERT INTO metadata_code_usages \
         (repo, object_ref, object_ref_key, member_path, usage_kind, file_path, line) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )?;
    let mut total = 0usize;
    let mut files = 0usize;
    for (rel, usages) in &parsed {
        files += 1;
        for u in usages {
            stmt.execute(params![
                REPO_DEFAULT,
                &u.object_ref,
                &u.object_ref_key,
                &u.member_path,
                u.usage_kind,
                rel,
                u.line as i64,
            ])?;
            total += 1;
        }
    }
    drop(stmt);
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        total as u64,
        "обращение",
        "обращения",
        "обращений",
    ));
    tracing::info!(
        "metadata_code_usages (XML): {} обращений из {} .xml",
        total,
        files
    );
    Ok(())
}

/// Признаки неполного разбора объектных XML (#138) — пересобираются вместе со
/// структурой: файл, разобранный не до конца, и файл, который не прочитался.
/// Признак ставится на копию объекта (основа или расширение), его владелец —
/// полное имя объекта.
fn record_object_parse_issues(
    scan: &RepoScan,
    harvest: &XmlHarvest,
    conn: &rusqlite::Connection,
) -> Result<()> {
    clear_parse_issues(conn, ISSUE_OBJECT, None)?;
    let full_name_of = |path: &Path| -> Option<String> {
        let folder = path.parent()?.file_name()?.to_str()?;
        let meta_type = OBJECT_FOLDERS.iter().find(|(f, _)| *f == folder)?.1;
        let stem: String =
            unicode_normalization::UnicodeNormalization::nfc(path.file_stem()?.to_str()?).collect();
        (!stem.is_empty()).then(|| format!("{meta_type}.{stem}"))
    };
    let partial = harvest
        .objects
        .iter()
        .filter(|o| o.structured)
        .filter_map(|o| {
            let reason = o.structure.as_ref()?.incomplete.clone()?;
            Some((&o.path, reason))
        });
    let unreadable = harvest
        .unreadable
        .iter()
        .map(|(path, reason)| (path, format!("файл объекта не прочитан: {reason}")));
    for (path, reason) in partial.chain(unreadable) {
        if let Some(full_name) = full_name_of(path) {
            let source = rel_path(&scan.repo_root, path);
            set_parse_issue(conn, &source, ISSUE_OBJECT, &full_name, Some(&reason))?;
        }
    }
    Ok(())
}

/// Заполнить `metadata_objects.attributes_json` полной структурой объектов.
///
/// Для КАЖДОГО объекта структура аккумулируется по ВСЕМ sub-config'ам (base +
/// расширения) и мерджится (base-first, см. `ObjectStructure::merge_from`) —
/// иначе последняя обработанная sub-config затирала бы базовую структуру (баг
/// до 0.21.0: тяжёлый документ с 145 реквизитами получал 1 реквизит из
/// расширения). Затем UPDATE строки `metadata_objects` по `full_name` (строки
/// уже созданы `index_metadata_objects`). Объекты без структуры остаются с
/// `attributes_json = NULL`.
pub(crate) fn index_object_attributes(
    scan: &RepoScan,
    harvest: &XmlHarvest,
    conn: &rusqlite::Connection,
) -> Result<()> {
    let sub_roots = &scan.sub_roots;
    if sub_roots.is_empty() {
        return Ok(());
    }

    // Аккумулируем структуру каждого объекта по всем sub-config'ам. Структуры
    // уже разобраны единым чтением корневых XML (`harvest.rs`);
    // merge_from добавляет только новые поля расширений.
    let mut acc: std::collections::HashMap<String, std::borrow::Cow<'_, ObjectStructure>> =
        std::collections::HashMap::new();
    for sub_root in sub_roots {
        for (folder, meta_type) in OBJECT_FOLDERS {
            let dir = sub_root.join(folder);
            if !dir.is_dir() {
                continue;
            }
            for obj in harvest.objects.iter().filter(|o| {
                o.structured && o.folder == *folder && o.path.parent() == Some(dir.as_path())
            }) {
                if obj.stem.is_empty() {
                    continue;
                }
                let structure = match &obj.structure {
                    Some(s) if !s.is_empty() => s,
                    _ => continue,
                };
                let full_name = format!("{}.{}", meta_type, obj.stem);
                match acc.get_mut(&full_name) {
                    Some(existing) => existing.to_mut().merge_from(structure),
                    None => {
                        acc.insert(full_name, std::borrow::Cow::Borrowed(structure));
                    }
                }
            }
        }
    }

    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    conn.execute("BEGIN", [])?;
    record_object_parse_issues(scan, harvest, conn)?;
    let mut stmt = conn.prepare(
        "UPDATE metadata_objects SET attributes_json = ? WHERE repo = ? AND full_name = ?",
    )?;
    let mut filled: usize = 0;
    let mut missing = Vec::new();
    for (full_name, structure) in &acc {
        if structure.is_empty() {
            continue;
        }
        let changed = stmt.execute(params![
            structure.to_json().to_string(),
            REPO_DEFAULT,
            full_name,
        ])?;
        if changed == 0 {
            missing.push(full_name.clone());
        } else {
            filled += changed;
        }
    }
    drop(stmt);
    conn.execute("COMMIT", [])?;
    if !missing.is_empty() {
        tracing::warn!(
            "object_attributes: {} объектов отсутствуют в реестре, примеры: {:?}",
            missing.len(),
            missing.iter().take(5).collect::<Vec<_>>()
        );
    }

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        filled as u64,
        "объект",
        "объекта",
        "объектов",
    ));
    tracing::info!(
        "object_attributes: заполнено attributes_json у {} объектов ({} sub-config, base-first merge)",
        filled,
        sub_roots.len()
    );
    Ok(())
}

/// Заполнить `metadata_objects.synonym` для ВСЕХ объектов (вариант B): отдельный
/// лёгкий проход по корневым XML всех папок типов в каждой sub-config. В отличие
/// от `index_object_attributes` (только OBJECT_FOLDERS — объекты со структурой),
/// покрывает и CommonModule/Constant/CommonPicture/FunctionalOption/… Берёт лишь
/// шапку (meta_type/name/synonym) — `parse_object_header_xml` прерывается на
/// `<ChildObjects>`, поэтому дёшев. UPDATE по full_name: записи уже созданы
/// `index_metadata_objects`; для отсутствующих UPDATE — no-op. base-приоритет
/// (sub_roots: base первым → его synonym не перетирается расширением).
///
/// Подписи по языкам (`synonyms_json`, #123) берутся из той же копии, что и
/// основной синоним, и пишутся тем же UPDATE: отдельного прохода по файлам и
/// отдельной записи на объект нет.
pub(crate) fn index_object_synonyms(
    scan: &RepoScan,
    harvest: &XmlHarvest,
    conn: &rusqlite::Connection,
) -> Result<()> {
    let sub_roots = &scan.sub_roots;
    if sub_roots.is_empty() {
        return Ok(());
    }
    // full_name → (основной синоним, synonyms_json той же копии).
    let mut syn: std::collections::HashMap<String, (String, Option<String>)> =
        std::collections::HashMap::new();
    let objects = scan.by_sub_root(&harvest.objects, |o| &o.path);
    for sub_root in sub_roots {
        // Шапки корневых XML всех папок типов области уже разобраны единым
        // чтением (`harvest.rs`) — берём готовые (meta_type, name, synonym).
        for obj in objects.get(sub_root.as_path()).into_iter().flatten() {
            if let Some((mt, nm)) = &obj.header {
                if let Some(s) = &obj.synonym {
                    if !s.is_empty() {
                        syn.entry(format!("{}.{}", mt, nm))
                            .or_insert_with(|| (s.clone(), synonyms_json(&obj.synonyms)));
                    }
                }
            }
        }
        // Вложенные подсистемы лежат на два уровня глубже
        // (`Subsystems/<Родитель>/Subsystems/<Ребёнок>.xml`) и под условие «файл
        // прямо внутри папки типа» не подходят — их шапка не читалась вовсе, и
        // синоним оставался пустым у подавляющего большинства подсистем (E-6).
        // Обходим папку подсистем деревом, как это уже делает заведение перечня
        // объектов. Верхнеуровневые повторно не перетираются: `or_insert`.
        let subsystems_dir = sub_root.join("Subsystems");
        if subsystems_dir.is_dir() {
            for p in scan
                .nested_subsystems
                .iter()
                .filter(|p| p.starts_with(&subsystems_dir))
            {
                let content = match crate::xml::read_text(p) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                // Ключ — полное имя по пути, а не имя из шапки: у тёзок из
                // разных разделов шапка одинаковая (#120).
                let Some(full_name) = subsystem_full_name(&subsystems_dir, p) else {
                    continue;
                };
                if let Some((_mt, _nm, Some(s), labels)) = parse_object_header_xml_labels(&content)
                {
                    if !s.is_empty() {
                        syn.entry(full_name)
                            .or_insert_with(|| (s, synonyms_json(&labels)));
                    }
                }
            }
        }
    }

    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    conn.execute("BEGIN", [])?;
    let mut stmt = conn.prepare(
        "UPDATE metadata_objects SET synonym = ?, synonyms_json = ? \
         WHERE repo = ? AND full_name = ?",
    )?;
    let mut filled = 0usize;
    for (full_name, (synonym, labels)) in &syn {
        filled += stmt.execute(params![synonym, labels, REPO_DEFAULT, full_name])?;
    }
    drop(stmt);
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        filled as u64,
        "объект",
        "объекта",
        "объектов",
    ));
    tracing::info!("object_synonyms: заполнен synonym у {} объектов", filled);
    Ok(())
}

/// Полный проход механического обогащения термов (без LLM): для каждой
/// процедуры из `functions` собрать `terms` (слова имени + слова объекта +
/// синоним объекта + комментарий над процедурой) и записать в
/// `procedure_enrichment` с подписью `mech:v1`. Строки с ДРУГОЙ подписью
/// (LLM-enrich) не трогаются: свои строки предварительно сносятся, вставка —
/// `ON CONFLICT DO NOTHING`. Комментарии читаются с диска (один read на файл,
/// файлы сгруппированы по пути). См. `crate::terms`.
pub(crate) fn index_procedure_terms(repo_root: &Path, conn: &rusqlite::Connection) -> Result<()> {
    use crate::terms::{
        build_terms, extract_leading_comment, object_from_module_path, MECH_SIGNATURE,
    };

    // Синонимы объектов: full_name → synonym (один SELECT на репо).
    let mut syn: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT full_name, synonym FROM metadata_objects \
             WHERE repo = ?1 AND synonym IS NOT NULL AND synonym != ''",
        )?;
        let rows = stmt.query_map(params![REPO_DEFAULT], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows.flatten() {
            syn.insert(row.0, row.1);
        }
    }

    // Все BSL-процедуры, сгруппированные по файлу (ORDER BY path).
    let procs: Vec<(String, String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT fl.path, f.name, COALESCE(f.line_start, 0) FROM functions f \
             JOIN files fl ON fl.id = f.file_id \
             WHERE fl.path LIKE '%.bsl' OR fl.path LIKE '%/Ext/Form.bin' ORDER BY fl.path, f.line_start",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        rows.flatten().collect()
    };

    // Группы процедур по файлу: `procs` отсортирован по path, поэтому границы
    // файлов — это соседние различающиеся пути. Разбор комментариев и терминов
    // по файлам независим — раскладываем на ядра; вставка серийная.
    use rayon::prelude::*;
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for (i, (path, _, _)) in procs.iter().enumerate() {
        match groups.last_mut() {
            Some(last) if procs[last.0].0 == *path => last.1 = i + 1,
            _ => groups.push((i, i + 1)),
        }
    }
    let rows: Vec<(String, String)> = groups
        .par_iter()
        .flat_map_iter(|&(start, end)| {
            let path = procs[start].0.as_str();
            // Один read на файл: строки нужны для комментария над процедурой.
            let lines: Vec<String> = module_text(&repo_root.join(path.replace('\\', "/")))
                .map(|c| c.lines().map(String::from).collect())
                .unwrap_or_default();
            let object = object_from_module_path(path);
            let synonym = object
                .as_ref()
                .and_then(|(mt, nm)| syn.get(&format!("{}.{}", mt, nm)))
                .cloned();
            procs[start..end]
                .iter()
                .filter_map(|(_, name, line_start)| {
                    let comment = extract_leading_comment(&lines, (*line_start).max(0) as usize);
                    let terms = build_terms(
                        name,
                        object.as_ref().map(|(_, nm)| nm.as_str()),
                        synonym.as_deref(),
                        comment.as_deref(),
                    );
                    if terms.is_empty() {
                        None
                    } else {
                        Some((format!("{}::{}", path, name), terms))
                    }
                })
                .collect::<Vec<_>>()
        })
        .collect();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM procedure_enrichment WHERE repo = ?1 AND signature LIKE 'mech:%'",
        params![REPO_DEFAULT],
    )?;
    drop_orphan_terms(conn)?;
    let mut ins = conn.prepare(
        "INSERT INTO procedure_enrichment (repo, proc_key, terms, signature, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(repo, proc_key) DO NOTHING",
    )?;

    let mut filled = 0usize;
    for (proc_key, terms) in &rows {
        filled += ins.execute(params![REPO_DEFAULT, proc_key, terms, MECH_SIGNATURE, now])?;
    }
    drop(ins);
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        filled as u64,
        "процедура",
        "процедуры",
        "процедур",
    ));
    tracing::info!("procedure_terms: механически обогащено {} процедур", filled);
    Ok(())
}

/// Убрать слова модели о процедурах, которых в индексе больше нет (#195).
/// Вызывается, когда посчитанные строки уже снесены: в таблице остались только
/// строки модели, обычно их нет вовсе.
fn drop_orphan_terms(conn: &rusqlite::Connection) -> Result<()> {
    let keys: Vec<String> = conn
        .prepare("SELECT proc_key FROM procedure_enrichment WHERE repo = ?1")?
        .query_map(params![REPO_DEFAULT], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut alive = conn.prepare(
        "SELECT 1 FROM files fl JOIN functions f ON f.file_id = fl.id \
         WHERE fl.path = ?1 AND f.name = ?2",
    )?;
    let mut drop_row =
        conn.prepare("DELETE FROM procedure_enrichment WHERE repo = ?1 AND proc_key = ?2")?;
    for key in keys {
        let known = match key.rsplit_once("::") {
            Some((path, name)) => alive.exists(params![path, name])?,
            None => false,
        };
        if !known {
            drop_row.execute(params![REPO_DEFAULT, key])?;
        }
    }
    Ok(())
}

/// Сборка механических термов из staging (`_proc_terms_staging`, наполнен
/// parse-collector'ом в фазе параллельного парсинга) — БЕЗ повторного чтения
/// .bsl с диска. Синоним объекта подставляется по metadata_objects (синонимы
/// заполнены XML-слоем, идущим ДО этого шага). В конце staging дропается.
pub(crate) fn build_procedure_terms_from_staging(conn: &rusqlite::Connection) -> Result<()> {
    // Bulk-пересборка полнотекста: снимаем FTS-триггеры procedure_enrichment
    // на время массовой вставки (иначе триграммный токенайзер срабатывает
    // построчно на ~530k строк — доминирующая стоимость слоя). После вставки
    // один INSERT ... VALUES('rebuild') перестраивает FTS целиком за проход.
    // Триггеры возвращаем ВСЕГДА (даже при ошибке тела) — иначе после flush
    // на диск инкрементальный путь потеряет синхронизацию FTS.
    conn.execute_batch("DROP TRIGGER IF EXISTS pe_fts_insert; DROP TRIGGER IF EXISTS pe_fts_delete; DROP TRIGGER IF EXISTS pe_fts_update;")?;

    let body = || -> Result<()> {
        use crate::terms::{build_terms, MECH_SIGNATURE};

        let mut syn: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        {
            let mut stmt = conn.prepare("SELECT full_name, synonym FROM metadata_objects WHERE repo = ?1 AND synonym IS NOT NULL AND synonym != ''")?;
            let rows = stmt.query_map(params![REPO_DEFAULT], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows.flatten() {
                syn.insert(row.0, row.1);
            }
        }

        type StagedProcedureTerms = (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let staged: Vec<StagedProcedureTerms> = {
            let mut stmt = conn.prepare("SELECT proc_key, proc_name, object_meta_type, object_name, comment FROM _proc_terms_staging")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            rows.flatten().collect()
        };

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
        conn.execute("BEGIN", [])?;
        conn.execute(
            "DELETE FROM procedure_enrichment WHERE repo = ?1 AND signature LIKE 'mech:%'",
            params![REPO_DEFAULT],
        )?;
        drop_orphan_terms(conn)?;
        let mut filled = 0usize;
        {
            let mut ins = conn.prepare("INSERT INTO procedure_enrichment (repo, proc_key, terms, signature, updated_at) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(repo, proc_key) DO NOTHING")?;
            for (proc_key, proc_name, object_meta_type, object_name, comment) in &staged {
                let synonym = match (object_meta_type, object_name) {
                    (Some(mt), Some(nm)) => syn.get(&format!("{}.{}", mt, nm)).map(String::as_str),
                    _ => None,
                };
                let terms = build_terms(
                    proc_name,
                    object_name.as_deref(),
                    synonym,
                    comment.as_deref(),
                );
                if terms.is_empty() {
                    continue;
                }
                filled +=
                    ins.execute(params![REPO_DEFAULT, proc_key, terms, MECH_SIGNATURE, now])?;
            }
        }
        conn.execute("COMMIT", [])?;

        // FTS сняли с триггеров — перестраиваем полнотекст целиком из content-таблицы.
        conn.execute_batch(
            "INSERT INTO fts_procedure_enrichment(fts_procedure_enrichment) VALUES('rebuild');",
        )?;
        conn.execute_batch("DROP TABLE IF EXISTS _proc_terms_staging;")?;

        code_index_core::logging::stage_detail(code_index_core::logging::plural(
            filled as u64,
            "процедура",
            "процедуры",
            "процедур",
        ));
        tracing::info!(
            "procedure_terms (staging): механически обогащено {} процедур",
            filled
        );
        Ok(())
    };

    let result = body();
    // Вернуть FTS-триггеры при любом исходе тела.
    let recreated = conn
        .execute_batch(crate::schema::PE_FTS_TRIGGERS_DDL)
        .map_err(anyhow::Error::from);
    result.and(recreated)
}

pub(crate) fn index_metadata_forms(scan: &RepoScan, conn: &rusqlite::Connection) -> Result<()> {
    // Ищем `Form.xml` в любом дочернем `Forms/<Name>/[Ext/]Form.xml`.
    // Имя владельца восстанавливается из пути: ищем сегмент под
    // `Forms/`, значит путь выглядит как `<...>/<MetaType>/<OwnerName>/Forms/<FormName>/...Form.xml`.
    // Список файлов уже собран единым обходом (`scan.rs`). Разбор независимых
    // файлов — параллельно, запись — серийно.
    let repo_root = &scan.repo_root;
    use rayon::prelude::*;
    let entries: Vec<_> = scan
        .form_xmls
        .par_iter()
        .filter_map(|path| {
            // Path: .../<MetaType>/<OwnerName>/Forms/<FormName>/[Ext/]Form.xml
            let (owner_full, form_name) = decode_form_path(repo_root, path)?;
            Some((
                (owner_full, form_name),
                (rel_path(repo_root, path), parse_form_file(path)),
            ))
        })
        .collect();
    let mut forms = std::collections::BTreeMap::<_, Vec<_>>::new();
    for (key, source) in entries {
        forms.entry(key).or_default().push(source);
    }

    let count = forms.len() as u64;
    let mut errors = 0;
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM metadata_forms WHERE repo = ?",
        params![REPO_DEFAULT],
    )?;
    let mut stmt = tx.prepare(INSERT_XML_FORM)?;

    for ((owner_full, form_name), sources) in forms {
        errors += insert_xml_form(&mut stmt, &owner_full, &form_name, sources)?;
    }
    drop(stmt);
    tx.commit()?;

    let detail = code_index_core::logging::plural(count, "форма", "формы", "форм");
    code_index_core::logging::stage_detail(if errors == 0 {
        detail
    } else {
        format!("{detail}, файлов Form.xml с ошибками: {errors}")
    });
    tracing::info!(count, errors, "metadata_forms: индексация форм завершена");
    Ok(())
}

pub(crate) const INSERT_XML_FORM: &str = "INSERT INTO metadata_forms
     (repo, owner_full_name, form_name, handlers_json, source_paths_json, parse_errors_json)
     VALUES (?, ?, ?, ?, ?, ?)";

#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct FormXmlError {
    pub path: String,
    pub message: String,
}

pub(crate) fn insert_xml_form(
    stmt: &mut rusqlite::Statement<'_>,
    owner: &str,
    form: &str,
    sources: Vec<(String, Result<Vec<FormHandler>>)>,
) -> Result<usize> {
    let mut valid = Vec::new();
    let mut errors = Vec::new();
    for (path, result) in sources {
        match result {
            Ok(handlers) => valid.push((path, handlers)),
            Err(error) => {
                tracing::warn!("parse_form_file({path}): {error}");
                errors.push(FormXmlError {
                    path,
                    message: error.root_cause().to_string(),
                });
            }
        }
    }
    let (handlers, paths) = merged_form_handlers(valid, !errors.is_empty())?;
    errors.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let errors_json = (!errors.is_empty())
        .then(|| serde_json::to_string(&errors))
        .transpose()?;
    stmt.execute(params![
        REPO_DEFAULT,
        owner,
        form,
        handlers,
        paths,
        errors_json
    ])?;
    Ok(errors.len())
}

/// One public row for a form. For a shared form, keep the descriptor of each
/// binding so equal procedure names in different module copies stay distinct.
pub(crate) fn merged_form_handlers(
    mut sources: Vec<(String, Vec<crate::xml::forms::FormHandler>)>,
    scope_single: bool,
) -> Result<(String, String)> {
    sources.sort_by(|a, b| a.0.cmp(&b.0));
    sources.dedup_by(|a, b| a.0 == b.0);
    // Модуль обычной формы — сам этот файл: путь в привязке ведёт прямо к нему.
    let scoped = scope_single
        || sources.len() > 1
        || sources.iter().any(|(path, _)| is_form_bin(Path::new(path)));
    let handlers: Vec<_> = sources
        .iter()
        .flat_map(|(path, handlers)| {
            crate::xml::forms::handler_values(handlers, scoped.then_some(path.as_str()))
        })
        .collect();
    let paths: Vec<_> = sources.iter().map(|(path, _)| path).collect();
    Ok((
        serde_json::to_string(&handlers)?,
        serde_json::to_string(&paths)?,
    ))
}

/// Макеты, принадлежащие объектам (`<Вид>/<Объект>/Templates/<Имя>.xml`), —
/// в перечень объектов отдельными строками `<Вид>.<Объект>.Template.<Имя>`.
/// Общие макеты (папка `CommonTemplates`) сюда не попадают: они объекты
/// верхнего уровня и заводятся перечнем из оглавления конфигурации.
///
/// В перечень идёт только ПАСПОРТ макета: имя, синоним, владелец и вид
/// (табличный документ, схема компоновки…). Содержимое макета — отдельный
/// разговор: печатные формы доходят до десятков мегабайт и в индекс
/// намеренно не берутся. Чтобы отсутствие содержимого не выглядело как
/// пропажа объекта, в паспорт пишется признак `content_indexed` и размер
/// файла — по ним видно, что макет существует, а искать по его тексту
/// нельзя.
///
/// Идемпотентно: DELETE своих строк репо + INSERT. Обязана идти ПОСЛЕ
/// `index_metadata_objects` — та чистит весь перечень репо целиком.
pub(crate) fn index_object_templates(scan: &RepoScan, conn: &rusqlite::Connection) -> Result<()> {
    let repo_root = &scan.repo_root;
    // Список описаний макетов уже собран единым обходом: это XML, лежащий
    // ПРЯМО в папке `Templates` (`<...>/<ПапкаВида>/<Объект>/Templates/<Имя>.xml`).
    // Всё остальное внутри (`<Имя>/Ext/Template.xml` — само содержимое) обход
    // в эту категорию не относит. Файлы независимы — разбираем параллельно,
    // пишем серийно (SQLite — один писатель).
    use rayon::prelude::*;
    // При одинаковом полном имени остаётся первая запись, поэтому порядок задан
    // явно: по областям (основа первой), файлы вне областей — последними, внутри
    // групп — по пути. Иначе выбор копии зависел бы от обхода каталога (#145).
    let area_rank: std::collections::HashMap<&Path, usize> = scan
        .sub_roots
        .iter()
        .enumerate()
        .map(|(rank, root)| (root.as_path(), rank))
        .collect();
    let mut descriptors: Vec<&std::path::PathBuf> = scan.template_descriptors.iter().collect();
    descriptors.sort_by_cached_key(|path| {
        let rank = scan
            .sub_root_of(path)
            .and_then(|root| area_rank.get(root).copied());
        (rank.unwrap_or(usize::MAX), path.to_path_buf())
    });
    let rows: Vec<TemplateRow> = descriptors
        .par_iter()
        .filter_map(|path| template_row_from_path(repo_root, path))
        .collect();

    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM metadata_objects WHERE repo = ? AND meta_type = 'Template'",
        params![REPO_DEFAULT],
    )?;
    let mut count = 0usize;
    let mut without_content = 0usize;
    for row in &rows {
        let (inserted, content_indexed) = insert_template_row(conn, row)?;
        count += inserted;
        if !content_indexed {
            without_content += 1;
        }
    }
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        count as u64,
        "макет",
        "макета",
        "макетов",
    ));
    tracing::info!(
        "object_templates: заведено {} макетов объектов, из них без содержимого в индексе {}",
        count,
        without_content
    );
    Ok(())
}

/// Паспорт одного макета до записи в перечень.
pub(crate) struct TemplateRow {
    pub full_name: String,
    name: String,
    synonym: Option<String>,
    pub owner_full_name: String,
    template_type: Option<String>,
    content_rel: Option<String>,
    content_size: Option<u64>,
}

impl TemplateRow {
    /// Файл содержимого, если макет — схема компоновки.
    pub(crate) fn schema_content(&self) -> Option<&str> {
        self.content_rel
            .as_deref()
            .filter(|_| self.template_type.as_deref() == Some("DataCompositionSchema"))
    }
}

/// Как содержимое макета относится к текстовому индексу — по расширению файла.
#[derive(Debug, Clone, Copy, PartialEq)]
enum TemplateContentKind {
    /// Текст (XML схемы компоновки, `txt` и прочее) — индексируется общими
    /// правилами, вплоть до предела размера.
    Text,
    /// Табличный документ (`.mxlx` в 1C:EDT, `.mxl`): разметка ячеек, искать
    /// по ней нечего, а печатные формы доходят до 79 МБ.
    Spreadsheet,
    /// Двоичные данные и внешние компоненты — в индекс не попадают в принципе.
    Binary,
}

fn template_content_kind(rel: &str) -> TemplateContentKind {
    let ext = rel.rsplit('.').next().unwrap_or_default().to_lowercase();
    match ext.as_str() {
        "xml" | "txt" | "html" | "htm" | "json" | "css" | "js" | "dcs" => TemplateContentKind::Text,
        "mxlx" | "mxl" => TemplateContentKind::Spreadsheet,
        _ => TemplateContentKind::Binary,
    }
}

/// Файл с содержимым макета, лежащий в папке `dir`: первый файл с именем
/// `Template.<что угодно>`.
///
/// Расширение зависит от вида макета и по имени не угадывается: табличный
/// документ и схема компоновки лежат в `.xml`, в выгрузке 1C:EDT — в `.mxlx`
/// и `.dcs`, текстовый документ — в `.txt`, двоичные данные и внешние
/// компоненты — в своих форматах. Поэтому смотрим, что реально лежит в папке.
///
/// Файлов может оказаться несколько, например остался от прежнего вида макета.
/// Берётся подходящий виду `template_type`, а если такого нет — первый по имени:
/// порядок чтения папки у файловых систем разный (#176).
pub(crate) fn template_content_in_dir(
    dir: &Path,
    template_type: Option<&str>,
) -> Option<std::path::PathBuf> {
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.file_stem().and_then(|s| s.to_str()) == Some("Template"))
        .collect();
    files.sort();
    let expected = template_extensions(template_type);
    let fits = |p: &std::path::PathBuf| {
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        expected.iter().any(|e| e.eq_ignore_ascii_case(ext))
    };
    let at = files.iter().position(fits).unwrap_or(0);
    (at < files.len()).then(|| files.swap_remove(at))
}

/// Расширения файла содержимого по виду макета: первое — у выгрузки Конфигуратора,
/// остальные — у EDT.
fn template_extensions(template_type: Option<&str>) -> &'static [&'static str] {
    match template_type {
        Some("DataCompositionSchema") => &["xml", "dcs"],
        Some("DataCompositionAppearanceTemplate") => &["xml", "dcsat"],
        Some("SpreadsheetDocument") => &["xml", "mxlx"],
        Some("HTMLDocument") => &["xml", "htmldoc"],
        Some("GraphicalSchema") => &["xml", "scheme"],
        Some("TextDocument") => &["txt"],
        Some("BinaryData" | "ActiveDocument") => &["bin"],
        Some("AddIn") => &["bin", "addin"],
        _ => &[],
    }
}

/// Файл с содержимым макета формата Конфигуратора:
/// `Templates/<Имя>/Ext/Template.<чем-то>`.
fn template_content_path(
    descriptor: &Path,
    template_type: Option<&str>,
) -> Option<std::path::PathBuf> {
    template_content_in_dir(&descriptor.with_extension("").join("Ext"), template_type)
}

/// Собрать паспорт макета по пути его описания. `None` — файл не читается,
/// это не описание макета либо папка вида неизвестна.
pub(crate) fn template_row_from_path(repo_root: &Path, path: &Path) -> Option<TemplateRow> {
    template_row_of_owner(repo_root, path, template_owner_from_path(path)?)
}

/// То же для макета, владелец которого уже известен.
pub(crate) fn template_row_of_owner(
    repo_root: &Path,
    path: &Path,
    owner_full_name: String,
) -> Option<TemplateRow> {
    let content = crate::xml::read_text(path).ok()?;
    let (meta_type, name, synonym) = parse_object_header_xml(&content)?;
    if meta_type != "Template" {
        return None;
    }
    let template_type = parse_template_type(&content);
    let content_path = template_content_path(path, template_type.as_deref());
    let content_size = content_path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len());
    let content_rel = content_path.as_ref().map(|p| rel_path(repo_root, p));
    Some(TemplateRow {
        full_name: format!("{}.Template.{}", owner_full_name, name),
        name,
        synonym,
        owner_full_name,
        template_type,
        content_rel,
        content_size,
    })
}

/// Собрать паспорт макета по данным EDT: описание макета лежит не отдельным
/// файлом `Templates/<Имя>.xml`, а элементом `<templates>` в `.mdo` объекта-
/// владельца, содержимое — в `Templates/<Имя>/Template.<расширение>`
/// (расширение зависит от вида: `.dcs` у схемы компоновки, `.mxlx` у
/// табличного документа).
pub(crate) fn template_row_from_edt(
    repo_root: &Path,
    owner_full_name: &str,
    obj_dir: &Path,
    t: &MdoTemplate,
) -> TemplateRow {
    let content_path = template_content_in_dir(
        &obj_dir.join("Templates").join(&t.name),
        Some(&t.template_type),
    );
    let content_size = content_path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len());
    let content_rel = content_path.as_ref().map(|p| rel_path(repo_root, p));
    TemplateRow {
        full_name: format!("{}.Template.{}", owner_full_name, t.name),
        name: t.name.clone(),
        synonym: t.synonym.clone(),
        owner_full_name: owner_full_name.to_string(),
        template_type: Some(t.template_type.clone()),
        content_rel,
        content_size,
    }
}

/// Записать паспорт макета в перечень. Возвращает (сколько строк добавлено,
/// проиндексировано ли содержимое). Транзакцию ведёт вызывающий.
///
/// Заимствованный расширением макет даёт то же полное имя — приоритет за
/// первой записью, как у форм и объектов.
pub(crate) fn insert_template_row(
    conn: &rusqlite::Connection,
    row: &TemplateRow,
) -> Result<(usize, bool)> {
    let content_indexed = match &row.content_rel {
        Some(rel) => conn
            .query_row("SELECT 1 FROM files WHERE path = ?1", params![rel], |_| {
                Ok(())
            })
            .is_ok(),
        None => false,
    };
    let mut passport = serde_json::json!({
        "owner": row.owner_full_name,
        "content_indexed": content_indexed,
    });
    if let Some(t) = &row.template_type {
        passport["template_type"] = serde_json::json!(t);
    }
    if let Some(rel) = &row.content_rel {
        passport["content_file"] = serde_json::json!(rel);
    }
    if let Some(size) = row.content_size {
        passport["content_size_bytes"] = serde_json::json!(size);
    }
    if !content_indexed {
        // Причина называется по факту, а не общей фразой: искать по тексту
        // нельзя в обоих случаях, но «файл двоичный» и «файл слишком велик» —
        // разные ответы на вопрос «а что с этим делать».
        passport["content_note"] = serde_json::json!(match &row.content_rel {
            None => "у макета нет файла содержимого в выгрузке — есть только его описание",
            Some(rel) if template_content_kind(rel) == TemplateContentKind::Spreadsheet =>
                "табличный документ (.mxlx / .mxl) в индекс не берётся: \
                 печатные формы доходят до 79 МБ, искать по разметке ячеек нечего; \
                 сам макет существует",
            Some(rel) if template_content_kind(rel) == TemplateContentKind::Binary =>
                "содержимое макета двоичное (внешняя компонента, двоичные данные) — \
                 в индекс не берётся; сам макет существует",
            Some(_) =>
                "содержимое макета не проиндексировано: файл превышает предел размера \
                 текстового файла (настройка max_file_size) — поиск по его тексту \
                 работать не будет, сам макет существует",
        });
    }
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO metadata_objects \
         (repo, full_name, meta_type, name, synonym, attributes_json, full_name_key) \
         VALUES (?, ?, 'Template', ?, ?, ?, ?)",
        params![
            REPO_DEFAULT,
            &row.full_name,
            &row.name,
            &row.synonym,
            &passport.to_string(),
            &row.full_name.to_lowercase(),
        ],
    )?;
    Ok((inserted, content_indexed))
}

/// Владелец макета по пути его описания: `<...>/Catalogs/Контрагенты/Templates/X.xml`
/// → `Catalog.Контрагенты`. `None`, если раскладка не похожа на выгрузку 1С
/// либо папка вида неизвестна.
pub(crate) fn template_owner_from_path(path: &Path) -> Option<String> {
    let templates_dir = path.parent()?;
    let object_dir = templates_dir.parent()?;
    let object = object_dir.file_name()?.to_str()?;
    let folder = object_dir.parent()?.file_name()?.to_str()?;
    let meta_type = ALL_OBJECT_FOLDERS
        .iter()
        .find(|(plural, _)| *plural == folder)
        .map(|(_, singular)| *singular)?;
    // Макеты внешних обработок ведёт свой слой, под своими именами.
    if is_external_object_dir(object_dir) {
        return None;
    }
    Some(format!(
        "{}.{}",
        meta_type,
        object.nfc().collect::<String>()
    ))
}

pub(crate) fn index_event_subscriptions(
    scan: &RepoScan,
    conn: &rusqlite::Connection,
) -> Result<()> {
    index_subscription_defined_types(scan, conn)?;
    // Подписки на события могут быть в нескольких sub-config'ах
    // (base/EventSubscriptions/, extensions/<EF_X>/EventSubscriptions/...).
    // Список файлов уже собран единым обходом с проверкой корня области.
    let mut count = 0usize;
    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    conn.execute("BEGIN", [])?;
    conn.execute(
        "DELETE FROM event_subscriptions WHERE repo = ?",
        params![REPO_DEFAULT],
    )?;
    clear_parse_issues(conn, ISSUE_SUBSCRIPTION, None)?;
    for path in &scan.event_sub_xmls {
        note_subscription_damage(&scan.repo_root, conn, path)?;
        match parse_event_subscription_file(path) {
            Ok(Some(sub)) => {
                insert_event_subscription(&scan.repo_root, conn, path, &sub)?;
                count += 1;
            }
            Ok(None) => {}
            Err(e) => tracing::warn!("parse_event_subscription_file({}): {}", path.display(), e),
        }
    }
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        count as u64,
        "подписка",
        "подписки",
        "подписок",
    ));
    tracing::info!("event_subscriptions: проиндексировано {} подписок", count);
    Ok(())
}
