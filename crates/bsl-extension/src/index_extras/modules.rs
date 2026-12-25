//! Перечень модулей конфигурации: поиск владельца модуля, классификация
//! типа и ведение строк как полным проходом, так и пофайлово.

use crate::module_constants::{module_type_by_filename, property_id_by_type};
use crate::xml::config_dump_info::parse_config_dump_info;
use crate::xml::object_uuid::{
    extract_command_uuid_from_file, extract_form_uuid_any_from_file, extract_object_uuid_from_file,
};
use anyhow::Result;
use rusqlite::params;
use std::path::Path;
use walkdir::WalkDir;

use super::*;

/// Миграция: старый ключ UNIQUE(repo, full_name) без extension_name терял
/// модули расширений-доработок (то же имя, что в base) через INSERT OR IGNORE,
/// а `insert_module_row` с его `ON CONFLICT(repo, full_name, extension_name)`
/// на такой таблице падает вовсе. Обнаружив старую схему — пересоздаём таблицу
/// с новым ключом. Транзакцией управляет вызывающий.
pub(crate) fn migrate_metadata_modules_key(conn: &rusqlite::Connection) -> Result<()> {
    let old_ddl: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='metadata_modules'",
            [],
            |r| r.get(0),
        )
        .ok();
    if let Some(ddl) = old_ddl {
        if !ddl.contains("extension_name)") {
            conn.execute("DROP TABLE metadata_modules", [])?;
            conn.execute(crate::schema::METADATA_MODULES_DDL, [])?;
            for idx_ddl in crate::schema::METADATA_MODULES_INDEXES {
                conn.execute(idx_ddl, [])?;
            }
            tracing::info!(
                "metadata_modules: миграция схемы — UNIQUE ключ дополнен extension_name"
            );
        }
    }
    Ok(())
}

/// Тот же перенос ключа, но в собственной транзакции — для точечных путей,
/// которые своей не ведут. Полные проходы зовут `migrate_metadata_modules_key`
/// напрямую, изнутри уже открытой транзакции.
pub(crate) fn migrate_metadata_modules_key_tx(conn: &rusqlite::Connection) -> Result<()> {
    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    conn.execute("BEGIN", [])?;
    migrate_metadata_modules_key(conn)?;
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Заполнить `metadata_modules` — таблицу с UUID/property_id/configVersion
/// каждого BSL-модуля, нужную для отладки через dbgs.
///
/// Алгоритм:
///   1. Найти все Configuration.xml в репо (multi-config layout).
///   2. Для каждой sub-config:
///      * extension_name = относительный путь от repo_root до родителя
///        Configuration.xml (например `extensions/EF_X`); пустая строка для
///        классической single-config-выгрузки и для `base/`.
///      * config_versions = parse_config_dump_info(<sub-root>) → uuid → ver.
///      * Обходим .bsl-файлы под этой sub-root, классифицируем тип модуля
///        по имени файла + сегментам пути, находим XML-владельца, извлекаем
///        его UUID и записываем тройку `(object_id, property_id, config_version)`.
pub(crate) fn index_metadata_modules(
    scan: &RepoScan,
    harvest: &XmlHarvest,
    conn: &rusqlite::Connection,
) -> Result<()> {
    let repo_root = &scan.repo_root;
    // Идентификаторы владельцев уже разобраны единым чтением XML (`harvest.rs`):
    // объектный XML читается один раз на всю конфигурацию, а не на каждый .bsl
    // (для модулей команд — не на каждую команду).
    let ids = harvest.id_cache();
    // Области выгрузки — родители Configuration.xml в порядке обхода; тот же
    // набор, что у прежнего отдельного обхода `max_depth(3)`.
    let sub_configs: Vec<std::path::PathBuf> = scan
        .config_paths
        .iter()
        .filter_map(|p| p.parent().map(std::path::Path::to_path_buf))
        .collect();
    if sub_configs.is_empty() {
        return Ok(());
    }

    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    conn.execute("BEGIN", [])?;
    migrate_metadata_modules_key(conn)?;
    conn.execute(
        "DELETE FROM metadata_modules WHERE repo = ?",
        params![REPO_DEFAULT],
    )?;
    let mut total: usize = 0;
    // Версии модулей: по одному разбору ConfigDumpInfo.xml на область ЗАРАНЕЕ.
    // Так параллельный проход не делит общий изменяемый кэш: каждый поток
    // читает готовую карту своей области.
    let mut versions_by_sub_root: std::collections::HashMap<
        std::path::PathBuf,
        std::collections::HashMap<String, String>,
    > = std::collections::HashMap::new();
    for sub_root in &sub_configs {
        let versions = parse_config_dump_info(sub_root).unwrap_or_else(|e| {
            tracing::warn!(
                "ConfigDumpInfo {}: {} — версия модуля не определена",
                sub_root.display(),
                e
            );
            Default::default()
        });
        versions_by_sub_root.insert(sub_root.clone(), versions);
    }

    // Файлы всех областей — плоский список пар (область, путь): строки
    // собираются параллельно, вставка серийная (SQLite — один писатель).
    let files = scan.by_sub_root(&scan.bsl_files, |path| path);
    let pairs: Vec<(&std::path::PathBuf, &std::path::PathBuf)> = sub_configs
        .iter()
        .filter_map(|sub_root| Some((sub_root, files.get(sub_root.as_path())?)))
        .flat_map(|(sub_root, paths)| paths.iter().map(move |path| (sub_root, *path)))
        .collect();
    use rayon::prelude::*;
    let empty_versions = std::collections::HashMap::new();
    let rows: Vec<Option<ModuleRow>> = pairs
        .par_iter()
        .map(|(sub_root, path)| {
            let versions = versions_by_sub_root
                .get(*sub_root)
                .unwrap_or(&empty_versions);
            // Строку собирает тот же хелпер, что и пофайловая ветка инкремента.
            // Раньше здесь лежала своя копия той же логики, и правка одной
            // стороны не действовала во второй (E-7).
            build_module_row_prefilled(repo_root, path, versions, Some(&ids))
        })
        .collect();

    let skipped = rows.iter().filter(|r| r.is_none()).count();
    for row in rows.into_iter().flatten() {
        insert_module_row(conn, &row)?;
        total += 1;
    }
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        total as u64,
        "модуль",
        "модуля",
        "модулей",
    ));
    tracing::info!(
        "metadata_modules: записано {} модулей из {} sub-configs (пропущено файлов: {})",
        total,
        sub_configs.len(),
        skipped,
    );
    Ok(())
}

/// Данные одной строки `metadata_modules`, собранные из `.bsl`-модуля. Отделены
/// от вставки, чтобы одну логику (classify/owner/uuid/config_version) использовать
/// и пофайлово (`update_metadata_module_for_file`), и по-объектно
/// (`refresh_module_rows`) в рамках одной транзакции.
pub(crate) struct ModuleRow {
    full_name: String,
    object_name: String,
    effective_type: &'static str,
    object_id: String,
    property_id: &'static str,
    config_version: Option<String>,
    code_path: String,
    extension_name: String,
}

impl ModuleRow {
    /// Модуль внешней обработки: версии конфигурации у него нет.
    pub(crate) fn external(
        code_path: String,
        object_name: String,
        effective_type: &'static str,
        object_id: String,
        property_id: &'static str,
        area: &str,
    ) -> Self {
        Self {
            full_name: format!("{object_name}.{effective_type}"),
            object_name,
            effective_type,
            object_id,
            property_id,
            config_version: None,
            code_path,
            extension_name: area.to_string(),
        }
    }
}

/// Собрать строку `metadata_modules` из одного `.bsl` (те же хелперы classify/
/// owner/uuid, что у `index_metadata_modules` → полная эквивалентность). Не
/// .bsl-модуль известного типа / без владельца / без UUID → `None` (no-op у
/// вызывающего). `config_version` (только для точности dbgs-breakpoints, не для
/// поиска) берётся из `ConfigDumpInfo.xml` sub-config'а через кэш `cfgver_cache`
/// на батч — чтобы не перечитывать опись для каждого `.bsl` большой пачки.
pub(crate) fn build_module_row(
    repo_root: &Path,
    bsl_path: &Path,
    cfgver_cache: &mut std::collections::HashMap<
        std::path::PathBuf,
        std::collections::HashMap<String, String>,
    >,
    ids: Option<&XmlIdCache>,
) -> Option<ModuleRow> {
    build_module_row_with(repo_root, bsl_path, ids, None, Some(cfgver_cache))
}

/// Как [`build_module_row`], но версии берутся из ГОТОВОЙ карты области
/// (`versions` — уже разобранный `ConfigDumpInfo.xml`): нужно параллельному
/// проходу полной индексации, где общий изменяемый кэш невозможен.
pub(crate) fn build_module_row_prefilled(
    repo_root: &Path,
    bsl_path: &Path,
    versions: &std::collections::HashMap<String, String>,
    ids: Option<&XmlIdCache>,
) -> Option<ModuleRow> {
    build_module_row_with(repo_root, bsl_path, ids, Some(versions), None)
}

fn build_module_row_with(
    repo_root: &Path,
    bsl_path: &Path,
    ids: Option<&XmlIdCache>,
    versions_ready: Option<&std::collections::HashMap<String, String>>,
    cfgver_cache: Option<
        &mut std::collections::HashMap<
            std::path::PathBuf,
            std::collections::HashMap<String, String>,
        >,
    >,
) -> Option<ModuleRow> {
    let file_name = bsl_path.file_name().and_then(|n| n.to_str())?;
    let module_type = module_type_by_filename(file_name)?;
    let (effective_type, owner_xml_kind) = classify_module(bsl_path, module_type);
    let property_id = property_id_by_type(effective_type)?;
    // Команда объекта лежит как `<Тип>/<Объект>/Commands/<Команда>/[Ext/]CommandModule.bsl`.
    // Собственного файла у команды нет — она описана внутри XML своего объекта,
    // поэтому общий разбор пути искал несуществующий `Commands/<Команда>.xml`,
    // владелец не находился и модуль пропускался молча (E-7). Владельцем считаем
    // объект, идентификатор берём у самой команды.
    let command_owner = if effective_type == "CommandModule" {
        find_object_command_owner(bsl_path)
    } else {
        None
    };
    let (object_name, uuid_opt) = match command_owner {
        Some((owner_xml_path, object_name, command_name)) => {
            // UUID команды уже мог быть извлечён единым разбором объектного XML.
            let uuid = match ids.and_then(|c| c.command_uuid(&owner_xml_path, &command_name)) {
                Some(uuid) => Some(uuid.to_string()),
                None => extract_command_uuid_from_file(&owner_xml_path, &command_name)
                    .ok()
                    .flatten(),
            };
            (object_name, uuid)
        }
        None => {
            let owner_info = match owner_xml_kind {
                OwnerKind::Form => find_form_owner(bsl_path),
                OwnerKind::Object => find_object_owner(bsl_path),
            };
            let (owner_xml_path, object_name) = owner_info?;
            // UUID владельца из единого разбора (если он там был) — иначе
            // читаем XML с диска, как раньше.
            let uuid = match ids.and_then(|c| c.file_uuid(&owner_xml_path)) {
                Some(uuid) => Some(uuid.to_string()),
                None => match owner_xml_kind {
                    OwnerKind::Form => extract_form_uuid_any_from_file(&owner_xml_path)
                        .ok()
                        .flatten(),
                    OwnerKind::Object => extract_object_uuid_from_file(&owner_xml_path)
                        .ok()
                        .flatten(),
                },
            };
            (object_name, uuid)
        }
    };
    let object_id = match uuid_opt {
        Some(u) if !u.is_empty() => u,
        _ => return None,
    };
    let sub_root =
        sub_root_for_path(repo_root, bsl_path).unwrap_or_else(|| repo_root.to_path_buf());
    let extension_name = compute_extension_name(repo_root, &sub_root);
    let config_version = match versions_ready {
        Some(v) => v.get(&object_id).cloned(),
        None => {
            let cache = cfgver_cache.expect("build_module_row_with: versions или cache");
            let map = cache.entry(sub_root.clone()).or_insert_with(|| {
                parse_config_dump_info(&sub_root).unwrap_or_else(|e| {
                    tracing::warn!(
                        "ConfigDumpInfo {}: {} — версия модуля не определена",
                        sub_root.display(),
                        e
                    );
                    Default::default()
                })
            });
            map.get(&object_id).cloned()
        }
    };
    let object_name: String =
        unicode_normalization::UnicodeNormalization::nfc(object_name.as_str()).collect();
    let full_name = format!("{}.{}", object_name, effective_type);
    let code_path = bsl_path
        .strip_prefix(repo_root)
        .unwrap_or(bsl_path)
        .to_string_lossy()
        .replace('\\', "/");
    Some(ModuleRow {
        full_name,
        object_name,
        effective_type,
        object_id,
        property_id,
        config_version,
        code_path,
        extension_name,
    })
}

/// Заполнить `metadata_modules` для выгрузки 1C:EDT.
///
/// Раскладка отличается от формата Конфигуратора: каталога `Ext` нет
/// (`<Тип>/<Объект>/ObjectModule.bsl`), модуль формы лежит в
/// `<Тип>/<Объект>/Forms/<Форма>/Module.bsl`, описание объекта — в
/// `<Объект>/<Объект>.mdo`, а идентификаторы форм и команд записаны
/// вложенными тегами внутри этого же `.mdo`.
///
/// `config_version` для EDT остаётся пустым: служебной описи выгрузки в этом
/// формате не существует, а выдумывать версию нельзя — её сверяет отладчик.
/// Остальные колонки заполняются так же, как у формата Конфигуратора.
pub(crate) fn index_metadata_modules_edt(
    repo_root: &Path,
    src_roots: &[std::path::PathBuf],
    conn: &rusqlite::Connection,
) -> Result<()> {
    let _ = conn.execute("ROLLBACK", []);
    conn.execute("BEGIN", [])?;
    // Та же миграция, что и у формата Конфигуратора: база прежних версий несёт
    // ключ без extension_name, и запись модуля падала бы на ON CONFLICT.
    migrate_metadata_modules_key(conn)?;
    conn.execute(
        "DELETE FROM metadata_modules WHERE repo = ?",
        params![REPO_DEFAULT],
    )?;

    // Один объект даёт до десятков модулей и форм — читаем его `.mdo` один раз.
    let mut mdo_cache: std::collections::HashMap<std::path::PathBuf, String> =
        std::collections::HashMap::new();
    let mut total = 0usize;

    let filter = DirFilter::load(repo_root);
    // Модули всех проектов EDT (#137), основа первой.
    for entry in src_roots.iter().flat_map(|src_root| {
        WalkDir::new(src_root)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| filter.allows(e))
            .filter_map(|e| e.ok())
    }) {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("bsl") {
            continue;
        }
        if let Some(row) = build_module_row_edt(repo_root, path, &mut mdo_cache) {
            insert_module_row(conn, &row)?;
            total += 1;
        }
    }
    conn.execute("COMMIT", [])?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        total as u64,
        "модуль",
        "модуля",
        "модулей",
    ));
    tracing::info!(
        "edt metadata_modules: {} модулей (src={})",
        total,
        src_roots
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

/// Собрать строку `metadata_modules` из одного `.bsl` выгрузки EDT.
/// Не модуль известного типа / без владельца / без идентификатора → `None`.
pub(crate) fn build_module_row_edt(
    repo_root: &Path,
    bsl_path: &Path,
    mdo_cache: &mut std::collections::HashMap<std::path::PathBuf, String>,
) -> Option<ModuleRow> {
    let file_name = bsl_path.file_name().and_then(|n| n.to_str())?;
    let module_type = module_type_by_filename(file_name)?;
    let module_dir = bsl_path.parent()?;
    let container = module_dir.parent()?;
    // У вложенной формы и команды служебный каталог находится между их
    // собственной папкой и папкой объекта-владельца.
    let child = match (module_type, container.file_name()?.to_str()?) {
        ("Module", "Forms") => Some(("forms", "Form", module_dir.file_name()?.to_str()?)),
        ("CommandModule", "Commands") => {
            Some(("commands", "Command", module_dir.file_name()?.to_str()?))
        }
        _ => None,
    };
    let obj_dir = if child.is_some() {
        container.parent()?
    } else {
        module_dir
    };
    let owner_name = obj_dir.file_name()?.to_str()?;
    let meta_folder = obj_dir.parent()?.file_name()?.to_str()?;
    if meta_folder == "src" || owner_name == "Configuration" {
        return None;
    }
    let effective_type =
        if module_type == "Module" && (child.is_some() || meta_folder == "CommonForms") {
            "FormModule"
        } else {
            module_type
        };
    let property_id = property_id_by_type(effective_type)?;
    let mdo_path = obj_dir.join(format!("{owner_name}.mdo"));

    let content = match mdo_cache.get(&mdo_path) {
        Some(c) => c,
        None => {
            let c = crate::xml::read_text(&mdo_path).ok()?;
            mdo_cache.entry(mdo_path.clone()).or_insert(c)
        }
    };

    // Имя владельца и источник идентификатора зависят от вида модуля:
    // форма и команда объекта описаны внутри `.mdo` владельца, остальные
    // модули принадлежат самому объекту.
    let (object_name, uuid) = if let Some((section, kind, child_name)) = child {
        (
            format!("{meta_folder}.{owner_name}.{kind}.{child_name}"),
            crate::xml::edt_mdo::parse_mdo_child_uuid(content, section, child_name),
        )
    } else {
        (
            format!("{meta_folder}.{owner_name}"),
            crate::xml::edt_mdo::parse_mdo_root_uuid(content),
        )
    };

    let object_id = match uuid {
        Some(u) if !u.is_empty() => u,
        _ => return None,
    };
    let code_path = bsl_path
        .strip_prefix(repo_root)
        .unwrap_or(bsl_path)
        .to_string_lossy()
        .replace('\\', "/");

    let object_name: String =
        unicode_normalization::UnicodeNormalization::nfc(object_name.as_str()).collect();
    // Проект расширения (#137): владелец модуля — расширение, иначе его строка
    // перекрыла бы одноимённый модуль основы по ключу перечня. Имя — путь
    // каталога `src` проекта от корня репозитория; у основы — пусто.
    let src_root = obj_dir.parent()?.parent()?;
    let extension_name = if crate::xml::edt_mdo::edt_src_is_extension(src_root)
        || crate::xml::edt_mdo::edt_src_in_extension_dir(repo_root, src_root)
    {
        src_root
            .strip_prefix(repo_root)
            .unwrap_or(src_root)
            .to_string_lossy()
            .replace('\\', "/")
    } else {
        String::new()
    };
    Some(ModuleRow {
        full_name: format!("{}.{}", object_name, effective_type),
        object_name,
        effective_type,
        object_id,
        property_id,
        // Описи выгрузки в EDT нет — версия объекта неизвестна.
        config_version: None,
        code_path,
        extension_name,
    })
}

/// Вставка/обновление одной строки `metadata_modules`. Транзакцией управляет вызывающий.
pub(crate) fn insert_module_row(conn: &rusqlite::Connection, row: &ModuleRow) -> Result<()> {
    conn.execute(
        "INSERT INTO metadata_modules \
         (repo, full_name, object_name, module_type, object_id, property_id, \
          config_version, code_path, extension_name) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(repo, full_name, extension_name) DO UPDATE SET \
             object_name = excluded.object_name, \
             module_type = excluded.module_type, \
             object_id = excluded.object_id, \
             property_id = excluded.property_id, \
             config_version = excluded.config_version, \
             code_path = excluded.code_path",
        params![
            REPO_DEFAULT,
            &row.full_name,
            &row.object_name,
            row.effective_type,
            &row.object_id,
            row.property_id,
            row.config_version.as_deref(),
            &row.code_path,
            &row.extension_name,
        ],
    )?;
    Ok(())
}

/// Стоит ли уже в индексе такая строка модуля, не считая версии.
pub(crate) fn module_row_kept(
    conn: &rusqlite::Connection,
    code_path: &str,
    row: &ModuleRow,
) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM metadata_modules WHERE repo = ?1 AND code_path = ?2 \
             AND full_name = ?3 AND object_id = ?4 AND extension_name IS ?5",
        )?
        .exists(params![
            REPO_DEFAULT,
            code_path,
            &row.full_name,
            &row.object_id,
            &row.extension_name,
        ])?)
}

/// Заменить строку модуля `code_path` на `row` (`None` — строки быть не должно).
/// Возвращает, изменилась ли она. Транзакцию ведёт вызывающий.
pub(crate) fn replace_module_row(
    conn: &rusqlite::Connection,
    code_path: &str,
    row: Option<&ModuleRow>,
) -> Result<bool> {
    let same = match row {
        Some(row) => conn
            .prepare_cached(
                "SELECT 1 FROM metadata_modules WHERE repo = ?1 AND code_path = ?2 \
                 AND full_name = ?3 AND object_id = ?4 AND config_version IS ?5 \
                 AND extension_name IS ?6",
            )?
            .exists(params![
                REPO_DEFAULT,
                code_path,
                &row.full_name,
                &row.object_id,
                row.config_version.as_deref(),
                &row.extension_name,
            ])?,
        None => !conn
            .prepare_cached("SELECT 1 FROM metadata_modules WHERE repo = ?1 AND code_path = ?2")?
            .exists(params![REPO_DEFAULT, code_path])?,
    };
    if same {
        return Ok(false);
    }
    conn.execute(
        "DELETE FROM metadata_modules WHERE repo = ?1 AND code_path = ?2",
        params![REPO_DEFAULT, code_path],
    )?;
    if let Some(row) = row {
        insert_module_row(conn, row)?;
    }
    Ok(true)
}

/// Per-file точечное обновление `metadata_modules` для одного изменённого `.bsl`.
/// Закрывает дыру «строка нового модуля не заводится без Configuration.xml в
/// батче». Не .bsl-модуль известного типа / без владельца / без UUID → no-op.
pub(crate) fn update_metadata_module_for_file(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    bsl_path: &Path,
    cfgver_cache: &mut std::collections::HashMap<
        std::path::PathBuf,
        std::collections::HashMap<String, String>,
    >,
) -> Result<()> {
    let rel = rel_path(repo_root, bsl_path);
    if bsl_path.is_file() && has_module(conn, &rel)? {
        return Ok(());
    }
    let _ = conn.execute("ROLLBACK", []); // защита от cascade-ошибки
    conn.execute("BEGIN", [])?;
    // Сначала БЕЗУСЛОВНО снимаем прежнюю строку этого файла — как это делают
    // соседние пофайловые ветки (использования в коде, механические термы).
    // Без этого удалённый модуль остаётся в перечне навсегда (E-5): тип берётся
    // из имени файла, а владелец и его идентификатор — из XML объекта, который
    // на диске остался, поэтому строка успешно перезаписывалась уже после
    // исчезновения модуля, и инкремент расходился с полным пересбором.
    conn.execute(
        "DELETE FROM metadata_modules WHERE repo = ?1 AND code_path = ?2",
        params![REPO_DEFAULT, &rel],
    )?;
    if bsl_path.is_file() {
        if let Some(row) = build_module_row(repo_root, bsl_path, cfgver_cache, None) {
            insert_module_row(conn, &row)?;
        }
    }
    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Модули объекта, чьи строки `metadata_modules` сверяются с диском: записанные за
/// ним в перечне (по всем sub-config'ам, ключ `object_name`) и лежащие в его
/// каталогах во ВСЕХ `roots`. Симметрично `update_data_links_for_object`: при уходе
/// заимствователя опись расширения обнуляется, но `.bsl`-модули форм физически на
/// месте — пофайловый путь их не трогает, и `config_version` устаревал бы
/// (расхождение с полным reindex, пойман федеративным smoke на типовой торговой
/// конфигурации).
pub(crate) fn object_module_paths(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[std::path::PathBuf],
    xml_path: &Path,
) -> Result<Vec<String>> {
    // Папка (plural) и имя объекта — из пути корневого XML; `object_name` в
    // metadata_modules хранится как '<PluralFolder>.<Name>'.
    let folder = match xml_path
        .parent()
        .and_then(|d| d.file_name())
        .and_then(|s| s.to_str())
    {
        Some(s) => s.to_string(),
        None => return Ok(Vec::new()),
    };
    let stem = match xml_path.file_stem().and_then(|s| s.to_str()) {
        Some(s) => s.to_string(),
        None => return Ok(Vec::new()),
    };
    let object_name = format!(
        "{}.{}",
        folder,
        unicode_normalization::UnicodeNormalization::nfc(stem.as_str()).collect::<String>()
    );
    // Модули самого объекта (ObjectModule/ManagerModule: object_name точно) и его
    // форм/команд (object_name '<obj>.Form.X' / '<obj>.Command.Y': по LIKE). `_` в
    // имени для LIKE — любой символ: без экранирования к `Склад_А` попали бы и
    // модули форм объекта `Склад1А`.
    let mut modules: std::collections::BTreeSet<String> = conn
        .prepare(
            "SELECT code_path FROM metadata_modules \
             WHERE repo = ?1 AND (object_name = ?2 OR object_name LIKE ?3 ESCAPE '\\') \
               AND code_path IS NOT NULL",
        )?
        .query_map(
            params![
                REPO_DEFAULT,
                &object_name,
                format!("{}.%", like_escape(&object_name))
            ],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let filter = DirFilter::load(repo_root);
    for root in roots {
        let Some(obj_dir) = equivalent_path(&root.join(&folder).join(&stem)) else {
            continue;
        };
        if !obj_dir.is_dir() {
            continue;
        }
        for entry in WalkDir::new(&obj_dir)
            .into_iter()
            .filter_entry(|e| filter.allows(e))
            .filter_map(|e| e.ok())
        {
            let is_module = entry
                .path()
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("bsl"));
            if is_module && entry.file_type().is_file() {
                modules.insert(rel_path(repo_root, entry.path()));
            }
        }
    }
    Ok(modules.into_iter().collect())
}

/// Что искать как XML-владелец .bsl-файла модуля.
#[derive(Debug, Clone, Copy)]
pub(crate) enum OwnerKind {
    /// Форма: рядом с .bsl лежит Form.xml (его uuid — атрибут корня <Form>).
    Form,
    /// Обычный объект: на 1 уровень выше Ext-папки модуль/в самой папке
    /// объекта лежит `<Имя>.xml` с дочерним <Document/Catalog/.../> uuid="…".
    Object,
}

/// Уточнить тип модуля и определить как искать владельца.
/// Особый случай: Module.bsl внутри `Forms/<X>/Ext/Form/Module.bsl` — это
/// FormModule, а не CommonModule.Module.
pub(crate) fn classify_module(
    bsl_path: &Path,
    raw_type: &'static str,
) -> (&'static str, OwnerKind) {
    if raw_type == "Module" && form_module_directory(bsl_path).is_some() {
        return ("FormModule", OwnerKind::Form);
    }
    // CommandModule в `<Object>/Commands/<CmdName>/Ext/CommandModule.bsl` —
    // владелец = Commands/<CmdName>.xml. Не реализуем сейчас, фолбэк ниже —
    // owner = ближайший XML «вверху». Большинство CommandModule всё равно
    // отработают через find_object_owner.
    (raw_type, OwnerKind::Object)
}

/// Найти XML-владельца для модуля формы.
/// Обычные формы: `<...>/<MetaType>/<Owner>/Forms/<FormName>/[Ext/Form/]Module.bsl`;
/// общие формы:   `<...>/CommonForms/<FormName>/[Ext/Form/]Module.bsl`.
/// UUID формы живёт в `Forms/<FormName>.xml` (сосед папки формы,
/// иерархическая выгрузка DumpConfigToFiles, стиль MetaDataObject/Form) —
/// это основной случай; `<FormDir>/[Ext/]Form.xml` (uuid атрибутом корня) —
/// запасной layout-вариант.
/// Возвращает (путь к XML, owner_full_name).
pub(crate) fn find_form_owner(bsl_path: &Path) -> Option<(std::path::PathBuf, String)> {
    let dir = form_module_directory(bsl_path)?;
    let (owner, form_name) = form_owner_from_dir(dir).filter(|_| is_config_form_dir(dir))?;
    let name = if dir.parent()?.file_name()?.to_str()? == "CommonForms" {
        owner
    } else {
        format!("{owner}.Form.{form_name}")
    };
    let candidates = [
        dir.parent()?.join(format!("{form_name}.xml")),
        dir.join("Ext").join("Form.xml"),
        dir.join("Form.xml"),
    ];
    let xml_path = candidates.into_iter().find(|p| p.is_file())?;
    Some((xml_path, name))
}

/// Форма, которой принадлежит модуль `path`: `(владелец, имя)` как в
/// `metadata_forms`. Только по пути: файла может уже не быть.
pub(crate) fn form_of_module(path: &Path) -> Option<(String, String)> {
    use unicode_normalization::UnicodeNormalization;
    let (owner, name) = form_owner_from_dir(form_module_directory(path)?)?;
    Some((owner.nfc().collect(), name.nfc().collect()))
}

fn form_module_directory(path: &Path) -> Option<&Path> {
    let parts: Vec<_> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let (dir, _) = crate::form_bindings::form_dir(&parts)?;
    path.ancestors().nth(parts.len() - dir.len())
}

/// Найти владельца для модуля команды ОБЪЕКТА:
/// `<...>/<MetaType>/<OwnerName>/Commands/<CommandName>/[Ext/]CommandModule.bsl`.
/// Возвращает (путь к XML объекта, `<MetaType>.<OwnerName>.Command.<CommandName>`,
/// имя команды). Общие команды (`CommonCommands/<Имя>/Ext/CommandModule.bsl`)
/// сюда не попадают — у них нет сегмента `Commands`, их ведёт общий разбор пути.
pub(crate) fn find_object_command_owner(
    bsl_path: &Path,
) -> Option<(std::path::PathBuf, String, String)> {
    let module_dir = bsl_path.parent()?;
    let cmd_dir = if module_dir.file_name()?.to_str()? == "Ext"
        && module_dir.parent()?.parent()?.file_name()?.to_str()? == "Commands"
    {
        module_dir.parent()?
    } else {
        module_dir
    };
    let commands = cmd_dir.parent()?;
    if commands.file_name()?.to_str()? != "Commands" {
        return None;
    }
    let dir = commands.parent()?;
    if is_external_object_dir(dir) {
        return None;
    }
    let owner = dir.file_name()?.to_str()?;
    let meta_type = dir.parent()?.file_name()?.to_str()?;
    let name = cmd_dir.file_name()?.to_str()?;
    let owner_xml = dir.parent()?.join(format!("{owner}.xml"));
    if !owner_xml.is_file() {
        return None;
    }
    let full = format!("{meta_type}.{owner}.Command.{name}");
    Some((owner_xml, full, name.to_owned()))
}

/// Найти XML-файл владельца для не-form модуля.
/// Layout: `<...>/<MetaType>/<OwnerName>/[Ext/]<ModuleFile>.bsl`
/// → искать `<...>/<MetaType>/<OwnerName>.xml`.
/// Возвращает (путь к XML, owner_full_name = "<MetaType>.<OwnerName>").
pub(crate) fn find_object_owner(bsl_path: &Path) -> Option<(std::path::PathBuf, String)> {
    let module_dir = bsl_path.parent()?;
    let ext_owner = (module_dir.file_name()?.to_str()? == "Ext")
        .then(|| module_dir.parent())
        .flatten();
    for dir in ext_owner.into_iter().chain([module_dir]) {
        let owner_name = dir.file_name()?.to_str()?;
        let meta_type = dir.parent()?.file_name()?.to_str()?;
        let owner_xml = dir.with_extension("xml");
        if owner_xml.is_file() {
            // Модули внешних обработок ведёт свой слой.
            if is_external_object_dir(dir) {
                return None;
            }
            return Some((owner_xml, format!("{meta_type}.{owner_name}")));
        }
    }
    None
}

/// Точечное обновление `metadata_modules` для одного изменённого `.bsl`
/// выгрузки EDT. Кэш описаний объектов здесь не нужен: файл в батче один,
/// объект читается один раз.
pub(crate) fn update_metadata_module_for_file_edt(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    bsl_path: &Path,
) -> Result<()> {
    let mut cache = std::collections::HashMap::new();
    match build_module_row_edt(repo_root, bsl_path, &mut cache) {
        Some(row) => insert_module_row(conn, &row),
        None => Ok(()),
    }
}
