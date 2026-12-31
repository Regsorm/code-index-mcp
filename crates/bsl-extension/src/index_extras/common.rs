//! Общие части слоя надстройки: состав разбираемых папок, разбор путей
//! объектов, корни областей выгрузки, обслуживание статистики планировщика.

use crate::xml::edt_mdo::edt_src_in_extension_dir;
use crate::xml::object_attributes::{
    parse_object_belonging, parse_object_structure_file, ObjectStructure,
};
use anyhow::Result;
use rusqlite::params;
use std::path::Path;
use walkdir::WalkDir;

/// Папки выгрузки → singular meta_type. Объектные XML лежат прямо в этих
/// папках (`Catalogs/<Имя>.xml`). Перечислены типы со ссылочными
/// реквизитами/измерениями плюс те, у кого есть собственный тип значения
/// (константа, определяемый тип, параметр сеанса, общий реквизит, критерий
/// отбора) — у них нет реквизитов, но корневой `<Type>` есть, и без разбора
/// секция `value_types` теряется. Для типов без структуры вовсе
/// (CommonModule и прочие) открывать XML по-прежнему незачем.
pub(crate) const OBJECT_FOLDERS: &[(&str, &str)] = &[
    ("Catalogs", "Catalog"),
    ("Documents", "Document"),
    // Обработки и отчёты: их реквизиты не хранятся в базе данных, но ссылочные
    // типы у них настоящие. Разбор выгрузки EDT их читал, формат Конфигуратора —
    // нет, из-за чего графы связей двух форматов расходились (E-9).
    ("DataProcessors", "DataProcessor"),
    ("Reports", "Report"),
    ("InformationRegisters", "InformationRegister"),
    ("AccumulationRegisters", "AccumulationRegister"),
    ("AccountingRegisters", "AccountingRegister"),
    ("CalculationRegisters", "CalculationRegister"),
    ("ChartsOfCharacteristicTypes", "ChartOfCharacteristicTypes"),
    ("ChartsOfAccounts", "ChartOfAccounts"),
    ("ChartsOfCalculationTypes", "ChartOfCalculationTypes"),
    ("ExchangePlans", "ExchangePlan"),
    ("BusinessProcesses", "BusinessProcess"),
    ("Tasks", "Task"),
    // Перечисления: ссылочных реквизитов нет (data_links → 0 рёбер), но
    // нужны для get_object_structure → enum_values (B2). parse_object_structure_xml
    // собирает <EnumValue>, index_object_attributes пишет в attributes_json.
    ("Enums", "Enum"),
    // Типы без реквизитов, но с собственным типом значения (корневой <Type>).
    // Рёбер data_links не дают: парсер связей корневой <Type> не обрабатывает.
    ("Constants", "Constant"),
    ("DefinedTypes", "DefinedType"),
    ("SessionParameters", "SessionParameter"),
    ("CommonAttributes", "CommonAttribute"),
    ("FilterCriteria", "FilterCriterion"),
    // Регламентные задания: реквизитов нет, но в шапке лежит имя вызываемой
    // процедуры (MethodName) — связь «задание → код», и параметры перезапуска.
    ("ScheduledJobs", "ScheduledJob"),
    // Журналы документов: команды. Последовательности: измерения.
    ("DocumentJournals", "DocumentJournal"),
    ("Sequences", "Sequence"),
];

/// Полный маппинг «папка (plural) → meta_type» для ВСЕХ типов верхнего уровня,
/// выгружаемых как `<sub_root>/<Папка>/<Имя>.xml`. Надмножество `OBJECT_FOLDERS`
/// (там только типы со ссылочной структурой для data_links/attributes). Нужен
/// upsert-ветке перечня/синонима: она должна покрывать те же типы, что попадают
/// в `metadata_objects` из Configuration.xml (все `KNOWN_META_TYPES`), а не
/// только объекты со структурой. Полноту стережёт тест
/// `all_object_folders_cover_known_meta_types`.
pub(crate) const ALL_OBJECT_FOLDERS: &[(&str, &str)] = &[
    ("Subsystems", "Subsystem"),
    ("Catalogs", "Catalog"),
    ("Documents", "Document"),
    ("Enums", "Enum"),
    ("Constants", "Constant"),
    ("InformationRegisters", "InformationRegister"),
    ("AccumulationRegisters", "AccumulationRegister"),
    ("AccountingRegisters", "AccountingRegister"),
    ("CalculationRegisters", "CalculationRegister"),
    ("DataProcessors", "DataProcessor"),
    ("Reports", "Report"),
    ("CommonModules", "CommonModule"),
    ("ChartsOfCharacteristicTypes", "ChartOfCharacteristicTypes"),
    ("ChartsOfAccounts", "ChartOfAccounts"),
    ("ChartsOfCalculationTypes", "ChartOfCalculationTypes"),
    ("ExchangePlans", "ExchangePlan"),
    ("BusinessProcesses", "BusinessProcess"),
    ("Tasks", "Task"),
    ("DocumentJournals", "DocumentJournal"),
    ("FilterCriteria", "FilterCriterion"),
    ("EventSubscriptions", "EventSubscription"),
    ("ScheduledJobs", "ScheduledJob"),
    ("FunctionalOptions", "FunctionalOption"),
    ("FunctionalOptionsParameters", "FunctionalOptionsParameter"),
    ("DefinedTypes", "DefinedType"),
    ("CommonAttributes", "CommonAttribute"),
    ("DocumentNumerators", "DocumentNumerator"),
    ("StyleItems", "StyleItem"),
    ("SettingsStorages", "SettingsStorage"),
    ("WSReferences", "WSReference"),
    ("WebServices", "WebService"),
    ("HTTPServices", "HTTPService"),
    ("Styles", "Style"),
    ("Languages", "Language"),
    ("SessionParameters", "SessionParameter"),
    ("Roles", "Role"),
    ("CommonForms", "CommonForm"),
    ("CommonCommands", "CommonCommand"),
    ("CommandGroups", "CommandGroup"),
    ("CommonTemplates", "CommonTemplate"),
    ("CommonPictures", "CommonPicture"),
    ("XDTOPackages", "XDTOPackage"),
    ("Sequences", "Sequence"),
    ("Bots", "Bot"),
    ("ExternalDataSources", "ExternalDataSource"),
];

/// Repo-key для оффлайн-индексации (через `bsl-indexer index .`).
/// В реальном демоне используется alias из daemon.toml; пока этой
/// связки нет на стороне индексер — пишем как «default».
pub(crate) const REPO_DEFAULT: &str = "default";

/// Find the actual on-disk spelling of a file or directory. Do not pick an
/// arbitrary entry when a filesystem contains multiple canonical equivalents.
pub(crate) fn equivalent_path(path: &Path) -> Option<std::path::PathBuf> {
    use unicode_normalization::UnicodeNormalization;
    if path.exists() {
        return Some(path.to_path_buf());
    }
    let name = path.file_name()?.to_str()?;
    let wanted: String = name.nfc().collect();
    let mut found = None;
    for entry in std::fs::read_dir(path.parent()?).ok()?.flatten() {
        let entry_name = entry.file_name();
        let Some(entry_name) = entry_name.to_str() else {
            continue;
        };
        if entry_name.nfc().eq(wanted.chars()) {
            if found.is_some() {
                tracing::warn!("ambiguous Unicode-equivalent path: {}", path.display());
                return None;
            }
            found = Some(entry.path());
        }
    }
    found
}

/// По пути к корневому XML объекта определить `(meta_type, full_name)`.
/// Возвращает `None`, если файл не лежит прямо в одной из `OBJECT_FOLDERS`
/// (т.е. это не корневой XML объекта со ссылочными реквизитами/структурой).
pub(crate) fn object_full_name_from_path(xml_path: &Path) -> Option<(&'static str, String)> {
    use unicode_normalization::UnicodeNormalization;
    if xml_path.extension().and_then(|e| e.to_str()) != Some("xml") {
        return None;
    }
    let stem = xml_path.file_stem().and_then(|s| s.to_str())?;
    let parent_name = xml_path.parent()?.file_name()?.to_str()?;
    for (folder, meta_type) in OBJECT_FOLDERS {
        if *folder == parent_name {
            return Some((
                meta_type,
                format!("{}.{}", meta_type, stem.nfc().collect::<String>()),
            ));
        }
    }
    None
}

/// Как [`object_full_name_from_path`], но для ВСЕХ типов верхнего уровня
/// (`ALL_OBJECT_FOLDERS`), а не только объектов со ссылочной структурой.
/// Используется upsert-веткой перечня/синонима, которая должна вести те же
/// типы, что попадают в `metadata_objects` из Configuration.xml.
pub(crate) fn object_full_name_any(xml_path: &Path) -> Option<(&'static str, String)> {
    use unicode_normalization::UnicodeNormalization;
    if xml_path.extension().and_then(|e| e.to_str()) != Some("xml") {
        return None;
    }
    let stem = xml_path.file_stem().and_then(|s| s.to_str())?;
    let parent_name = xml_path.parent()?.file_name()?.to_str()?;
    for (folder, meta_type) in ALL_OBJECT_FOLDERS {
        if *folder == parent_name {
            return Some((
                meta_type,
                format!("{}.{}", meta_type, stem.nfc().collect::<String>()),
            ));
        }
    }
    None
}

/// Полное имя подсистемы по пути её описания внутри папки `Subsystems` области.
///
/// Вложенная подсистема адресуется цепочкой родителей — так её называют права
/// ролей и опись выгрузки: `Subsystem.Продажи.Subsystem.НастройкиИСправочники`.
/// Верхнеуровневая остаётся `Subsystem.<Имя>`. По листовому имени одноимённые
/// подсистемы разных разделов (и верхнеуровневая с вложенной тёзкой) сливались
/// в один узел с общим составом (#120).
///
/// Раскладки:
///   * Конфигуратор — `A.xml`, `A/Subsystems/B.xml`, `A/Subsystems/B/Subsystems/C.xml`;
///   * EDT — `A/A.mdo`, `A/Subsystems/B/B.mdo`.
///
/// `None` — путь не лежит под `subsystems_dir` или не повторяет эту раскладку
/// (служебные файлы `Ext/…`, формы, справка).
pub(crate) fn subsystem_full_name(subsystems_dir: &Path, descriptor: &Path) -> Option<String> {
    use unicode_normalization::UnicodeNormalization;
    let rel = descriptor.strip_prefix(subsystems_dir).ok()?;
    let mut parts: Vec<String> = Vec::new();
    for c in rel.components() {
        match c {
            std::path::Component::Normal(s) => parts.push(s.to_str()?.to_string()),
            _ => return None,
        }
    }
    let file = parts.pop()?;
    let file_path = Path::new(&file);
    let stem = file_path.file_stem()?.to_str()?.to_string();
    match file_path.extension().and_then(|e| e.to_str()) {
        Some("xml") => parts.push(stem),
        // EDT: описание лежит в каталоге своего имени.
        Some("mdo") if parts.last() == Some(&stem) => {}
        _ => return None,
    }
    // Чётные позиции — имена, нечётные — папки `Subsystems` между ними.
    if parts.len().is_multiple_of(2) {
        return None;
    }
    let mut names = Vec::with_capacity(parts.len() / 2 + 1);
    for (i, part) in parts.iter().enumerate() {
        if i % 2 == 1 {
            if part != "Subsystems" {
                return None;
            }
        } else if part.is_empty() {
            return None;
        } else {
            names.push(part.nfc().collect::<String>());
        }
    }
    Some(format!("Subsystem.{}", names.join(".Subsystem.")))
}

/// Папка `Subsystems` той области из `roots`, под которой лежит `path`
/// (ближайшая — самая длинная). Нужна пофайловым веткам, где области
/// выгрузки известны списком, а не готовым обходом.
pub(crate) fn subsystems_dir_of(
    roots: &[std::path::PathBuf],
    path: &Path,
) -> Option<std::path::PathBuf> {
    roots
        .iter()
        .map(|r| r.join("Subsystems"))
        .filter(|d| path.starts_with(d))
        .max_by_key(|d| d.components().count())
}

/// Множественная папка выгрузки по singular meta_type (обратный поиск в
/// `ALL_OBJECT_FOLDERS`): `Document` → `Documents`, `Report` → `Reports`.
/// `metadata_forms.owner_full_name` и `metadata_modules.object_name` хранят имя в
/// формате `<PluralFolder>.<Имя>` (проверено на боевом индексе; комментарий в
/// schema.rs про singular full_name модулей устарел — реально плюрал).
pub(crate) fn plural_folder(meta_type: &str) -> Option<&'static str> {
    ALL_OBJECT_FOLDERS
        .iter()
        .find(|(_folder, mt)| *mt == meta_type)
        .map(|(folder, _mt)| *folder)
}

/// Обратное к [`plural_folder`]: singular meta_type по имени папки выгрузки,
/// `CommonModules` → `CommonModule`. Имя папки приходит от пользователя
/// инструмента, поэтому регистр латиницы не учитывается.
pub(crate) fn meta_type_by_folder(folder: &str) -> Option<&'static str> {
    ALL_OBJECT_FOLDERS
        .iter()
        .find(|(f, _mt)| f.eq_ignore_ascii_case(folder))
        .map(|(_f, mt)| *mt)
}

/// Экранировать спецсимволы LIKE (`\`, `%`, `_`) для поиска по префиксу имени —
/// в именах 1С встречается `_` (например `ent_ВводНачислений`), без экранирования
/// он схлопнулся бы в «любой символ».
pub(crate) fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Заполняет `data_links.to_object_key = lower(to_object)` для строк с пустым
/// ключом. SQLite `lower()` кириллицу не берёт — считаем в Rust. Идемпотентно и
/// инкремент-безопасно: трогает только свежевставленные строки (`to_object_key=''`),
/// уже заполненные пропускает. Вызывать в той же транзакции после INSERT-ов.
pub(crate) fn backfill_data_link_keys(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let pending: Vec<(i64, String)> = {
        let mut sel = conn.prepare(
            "SELECT id, to_object FROM data_links \
             WHERE repo = ?1 AND to_object_key = '' AND to_object <> ''",
        )?;
        let rows = sel.query_map(params![REPO_DEFAULT], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut upd = conn.prepare("UPDATE data_links SET to_object_key = ?2 WHERE id = ?1")?;
    for (id, to_object) in pending {
        upd.execute(params![id, to_object.to_lowercase()])?;
    }
    Ok(())
}

/// Заполняет `role_rights.object_name_key = lower(object_name)` для строк с
/// пустым ключом (см. backfill_data_link_keys — та же мотивация по кириллице).
pub(crate) fn backfill_role_right_keys(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let pending: Vec<(i64, String)> = {
        let mut sel = conn.prepare(
            "SELECT id, object_name FROM role_rights \
             WHERE repo = ?1 AND object_name_key = '' AND object_name <> ''",
        )?;
        let rows = sel.query_map(params![REPO_DEFAULT], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut upd = conn.prepare("UPDATE role_rights SET object_name_key = ?2 WHERE id = ?1")?;
    for (id, object_name) in pending {
        upd.execute(params![id, object_name.to_lowercase()])?;
    }
    Ok(())
}

/// Удалить сведения о правах одной роли или всей конфигурации в транзакции вызывающего.
pub(crate) fn clear_role_rights(
    conn: &rusqlite::Connection,
    role: Option<&str>,
) -> rusqlite::Result<()> {
    clear_parse_issues(conn, ISSUE_RIGHTS, role)?;
    for table in ["role_rights", "role_rights_flags", "role_rights_details"] {
        if let Some(role) = role {
            conn.execute(
                &format!("DELETE FROM {table} WHERE repo = ?1 AND role_name = ?2"),
                params![REPO_DEFAULT, role],
            )?;
        } else {
            conn.execute(
                &format!("DELETE FROM {table} WHERE repo = ?1"),
                [REPO_DEFAULT],
            )?;
        }
    }
    Ok(())
}

/// Слой признака неполного разбора: права роли (`owner` — имя роли).
pub(crate) const ISSUE_RIGHTS: &str = "rights";
/// Слой признака неполного разбора: структура объекта (`owner` — полное имя).
pub(crate) const ISSUE_OBJECT: &str = "object";
/// Слой признака неполного разбора: состав конфигурации (`Configuration.xml`).
pub(crate) const ISSUE_CONFIGURATION: &str = "configuration";
/// Слой признака неполного разбора: описание подписки (`owner` — её имя).
pub(crate) const ISSUE_SUBSCRIPTION: &str = "subscription";

/// Записать признак неполного разбора файла (#138) или снять его (`None`).
pub(crate) fn set_parse_issue(
    conn: &rusqlite::Connection,
    path: &str,
    layer: &str,
    owner: &str,
    message: Option<&str>,
) -> rusqlite::Result<()> {
    match message {
        Some(message) => conn.execute(
            "INSERT OR REPLACE INTO metadata_parse_issues (repo, path, layer, owner, message) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![REPO_DEFAULT, path, layer, owner, message],
        ),
        None => conn.execute(
            "DELETE FROM metadata_parse_issues WHERE repo = ?1 AND path = ?2 AND layer = ?3",
            params![REPO_DEFAULT, path, layer],
        ),
    }
    .map(|_| ())
}

/// Отметить повреждённый файл слоя или снять признак, если файл цел или удалён.
pub(crate) fn note_file_damage(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    path: &Path,
    layer: &str,
    owner: &str,
) -> rusqlite::Result<()> {
    let damage = crate::xml::file_damage(path);
    let source = rel_path(repo_root, path);
    set_parse_issue(conn, &source, layer, owner, damage.as_deref())
}

/// Снять признаки слоя: у одного владельца или (`None`) у всех.
pub(crate) fn clear_parse_issues(
    conn: &rusqlite::Connection,
    layer: &str,
    owner: Option<&str>,
) -> rusqlite::Result<()> {
    match owner {
        Some(owner) => conn.execute(
            "DELETE FROM metadata_parse_issues WHERE repo = ?1 AND layer = ?2 AND owner = ?3",
            params![REPO_DEFAULT, layer, owner],
        ),
        None => conn.execute(
            "DELETE FROM metadata_parse_issues WHERE repo = ?1 AND layer = ?2",
            params![REPO_DEFAULT, layer],
        ),
    }
    .map(|_| ())
}

/// Признаки неполного разбора слоя: `(владелец, путь, сообщение)`, у одного
/// владельца или у всех. База прежней версии без таблицы даёт пустой список.
pub(crate) fn parse_issues(
    conn: &rusqlite::Connection,
    layer: &str,
    owner: Option<&str>,
) -> Vec<(String, String, String)> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT owner, path, message FROM metadata_parse_issues \
         WHERE repo = ?1 AND layer = ?2 AND (?3 IS NULL OR owner = ?3) ORDER BY owner, path",
    ) else {
        return Vec::new();
    };
    stmt.query_map(params![REPO_DEFAULT, layer, owner], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
    .map(|rows| rows.filter_map(|row| row.ok()).collect())
    .unwrap_or_default()
}

/// Признаки в ответе инструмента: `[{path, message}]` (и `owner`, если нужен).
pub(crate) fn parse_issues_json(
    issues: &[(String, String, String)],
    with_owner: Option<&str>,
) -> serde_json::Value {
    serde_json::Value::Array(
        issues
            .iter()
            .map(|(owner, path, message)| {
                let mut item = serde_json::json!({"path": path, "message": message});
                if let Some(key) = with_owner {
                    item[key] = serde_json::json!(owner);
                }
                item
            })
            .collect(),
    )
}

/// Записать явные разрешения в прежнюю таблицу, а флаги, RLS и запреты — отдельно.
/// `source` — путь файла прав от корня репозитория: по нему ставится признак,
/// если файл разобран не до конца (#138).
pub(crate) fn insert_role_access(
    conn: &rusqlite::Connection,
    role: &str,
    access: crate::xml::metadata_refs::RoleAccess,
    source: &str,
) -> rusqlite::Result<usize> {
    set_parse_issue(
        conn,
        source,
        ISSUE_RIGHTS,
        role,
        access.incomplete.as_deref(),
    )?;
    conn.execute(
        "INSERT INTO role_rights_flags VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (repo, role_name) DO UPDATE SET
           set_for_new_objects = max(role_rights_flags.set_for_new_objects, excluded.set_for_new_objects),
           set_for_attributes_by_default = max(role_rights_flags.set_for_attributes_by_default, excluded.set_for_attributes_by_default),
           independent_rights_of_child_objects = max(role_rights_flags.independent_rights_of_child_objects, excluded.independent_rights_of_child_objects)",
        params![REPO_DEFAULT, role, access.set_for_new_objects,
            access.set_for_attributes_by_default, access.independent_rights_of_child_objects],
    )?;
    let mut granted = conn.prepare_cached(
        "INSERT OR IGNORE INTO role_rights (repo, role_name, object_name, right_name) VALUES (?1, ?2, ?3, ?4)",
    )?;
    let mut detail = conn.prepare_cached(
        "INSERT OR IGNORE INTO role_rights_details
         (repo, role_name, object_name, right_name, granted, object_name_key)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut count = 0;
    for right in access.rights {
        if right.granted {
            count += granted.execute(params![
                REPO_DEFAULT,
                role,
                right.object_name,
                right.right_name
            ])?;
        }
        if right.restricted || !right.granted {
            detail.execute(params![
                REPO_DEFAULT,
                role,
                right.object_name,
                right.right_name,
                right.granted,
                right.object_name.to_lowercase()
            ])?;
        }
    }
    Ok(count)
}

/// Путь модуля относительно корня репо в формате `files.path`
/// (forward slash). Совпадает с конвенцией direct_edge_files/code_path.
pub(crate) fn rel_path(repo_root: &Path, abs: &Path) -> String {
    abs.strip_prefix(repo_root)
        .unwrap_or(abs)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Фильтр каталогов при обходе репозитория — то же правило, что у файлового
/// индекса ядра: встроенный список + `exclude_dirs` из `.code-index/config.json`.
#[derive(Clone)]
pub(crate) struct DirFilter {
    config: code_index_core::indexer::config::IndexConfig,
}

impl DirFilter {
    /// Загрузить исключения из `.code-index/config.json` репозитория. Ошибка
    /// чтения или разбора фильтрацию не отменяет: встроенный список исключений
    /// действует и на конфиге по умолчанию.
    pub(crate) fn load(repo_root: &Path) -> Self {
        match code_index_core::indexer::config::IndexConfig::load(repo_root) {
            Ok(config) => Self { config },
            Err(e) => {
                tracing::warn!(
                    "{}: не читается .code-index/config.json ({}), беру встроенный список исключений",
                    repo_root.display(),
                    e
                );
                Self {
                    config: code_index_core::indexer::config::IndexConfig::default(),
                }
            }
        }
    }

    /// Оставлять ли запись при обходе. Начальный каталог (depth 0) не
    /// отбрасывается никогда, файлы фильтр не трогает.
    pub(crate) fn allows(&self, entry: &walkdir::DirEntry) -> bool {
        if entry.depth() == 0 || !entry.file_type().is_dir() {
            return true;
        }
        match entry.file_name().to_str() {
            Some(name) => !self.config.is_excluded_dir(name),
            None => true,
        }
    }

    pub(crate) fn allows_file_path(&self, repo_root: &Path, path: &Path) -> bool {
        path.parent()
            .and_then(|parent| parent.strip_prefix(repo_root).ok())
            .is_some_and(|relative| {
                relative.components().all(|part| {
                    matches!(part, std::path::Component::Normal(_))
                        && !part
                            .as_os_str()
                            .to_str()
                            .is_some_and(|name| self.config.is_excluded_dir(name))
                })
            })
    }
}

/// Поставить области расширений (`extensions/`, `cfe/` в пути) после основных.
/// Первой идёт сама основа (корень репозитория или `base/`), дальше внутри групп
/// — по пути: порядок обхода каталога у файловых систем разный, а от порядка
/// областей зависит, чей реквизит останется при слиянии (#145). Без отдельного
/// места для основы её опережали бы области вроде `External/…`.
/// Папки выше корня репозитория не в счёт: сам репозиторий может лежать в `cfe/`.
pub(crate) fn sort_base_first(repo_root: &Path, roots: &mut [std::path::PathBuf]) {
    roots.sort_by_cached_key(|p| {
        (
            edt_src_in_extension_dir(repo_root, p),
            !compute_extension_name(repo_root, p).is_empty(),
            p.clone(),
        )
    });
}

/// Область `sub_root` — выгрузка расширения: лежит в `extensions`/`cfe` либо в
/// шапке `Configuration.xml` есть назначение расширения. Вторая основная
/// конфигурация репозитория (`cf_vendor`) расширением не считается.
fn is_extension_area(repo_root: &Path, sub_root: &Path) -> bool {
    use std::io::Read;
    if edt_src_in_extension_dir(repo_root, sub_root) {
        return true;
    }
    // Назначение стоит в начале `<Properties>`, до состава конфигурации:
    // читать оглавление целиком (мегабайты) ради каждого объекта незачем.
    let mut head = Vec::new();
    std::fs::File::open(sub_root.join("Configuration.xml"))
        .and_then(|file| file.take(64 * 1024).read_to_end(&mut head))
        .is_ok_and(|_| String::from_utf8_lossy(&head).contains("<ConfigurationExtensionPurpose"))
}

/// Собственный ли это объект расширения, судя по его копии в области
/// `sub_root`. Конфигуратор пишет `ObjectBelonging` только у заимствованных
/// объектов, поэтому копия без тега в области расширения — собственная (#140);
/// в прочих областях объект без тега принадлежит основе.
pub(crate) fn is_own_extension_object(repo_root: &Path, sub_root: &Path, content: &str) -> bool {
    if compute_extension_name(repo_root, sub_root).is_empty() {
        return false;
    }
    match parse_object_belonging(content) {
        Some(belonging) => belonging == "Native",
        None => is_extension_area(repo_root, sub_root),
    }
}

/// Папка с содержимым выгрузки (`Catalogs`, `Ext`) рядом с `Configuration.xml`
/// или проекта EDT рядом с `Configuration/Configuration.mdo`.
/// Других областей внутри неё нет, а файлов — почти вся выгрузка.
fn is_dump_content_dir(entry: &walkdir::DirEntry) -> bool {
    entry.depth() > 0
        && entry.file_type().is_dir()
        && entry.file_name().to_str().is_some_and(|name| {
            name == "Ext" || ALL_OBJECT_FOLDERS.iter().any(|(folder, _)| *folder == name)
        })
        && entry.path().parent().is_some_and(|p| {
            p.join("Configuration.xml").is_file()
                || p.join("Configuration/Configuration.mdo").is_file()
        })
}

/// Корни sub-config'ов репо: каталоги, содержащие `Configuration.xml`, на любой
/// глубине, в том же порядке, что у полного прохода (`RepoScan::sub_roots`).
/// Разойдись наборы, правка объекта при работающем демоне стирала бы из индекса
/// данные расширения, которого инкремент не видит.
/// base-роуты идут ПЕРВЫМИ — их структура приоритетна при мердже одноимённых
/// реквизитов (см. `ObjectStructure::merge_from`).
pub(crate) fn sub_config_roots(repo_root: &Path) -> Vec<std::path::PathBuf> {
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    let filter = DirFilter::load(repo_root);
    for entry in WalkDir::new(repo_root)
        .into_iter()
        .filter_entry(|e| filter.allows(e) && !is_dump_content_dir(e))
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() && entry.file_name().to_str() == Some("Configuration.xml") {
            if let Some(parent) = entry
                .path()
                .parent()
                .filter(|p| !super::is_unpacked_area(p))
            {
                roots.push(parent.to_path_buf());
            }
        }
    }
    sort_base_first(repo_root, &mut roots);
    roots
}

/// Структура объекта, слитая по всем его копиям в sub-config'ах (base +
/// расширения). Роуты должны быть отсортированы base-first (см.
/// `sub_config_roots`) — тогда базовые типы реквизитов приоритетны, а
/// расширения добавляют только свои новые поля/ТЧ. Возвращает `None`, если ни в
/// одной sub-config нет непустой структуры этого объекта.
/// Вторым элементом — копии объекта, разобранные не до конца или не
/// прочитанные: `(путь, причина)` (#138).
pub(crate) fn merged_object_structure(
    roots: &[std::path::PathBuf],
    folder: &str,
    stem: &str,
) -> (Option<ObjectStructure>, Vec<(std::path::PathBuf, String)>) {
    let mut acc: Option<ObjectStructure> = None;
    let mut issues = Vec::new();
    for root in roots {
        let path = root.join(folder).join(format!("{}.xml", stem));
        let Some(path) = equivalent_path(&path) else {
            continue;
        };
        match parse_object_structure_file(&path) {
            Ok(Some(s)) => {
                if let Some(reason) = &s.incomplete {
                    issues.push((path.clone(), reason.clone()));
                }
                if !s.is_empty() {
                    match acc.as_mut() {
                        Some(a) => a.merge_from(&s),
                        None => acc = Some(s),
                    }
                }
            }
            Ok(None) => {}
            Err(e) => issues.push((
                path.clone(),
                format!("файл объекта не прочитан: {}", e.root_cause()),
            )),
        }
    }
    (acc.filter(|s| !s.is_empty()), issues)
}

/// Извлечь (`owner_full_name`, `form_name`) из пути к Form.xml.
/// Возвращает None, если структура каталогов не похожа на выгрузку 1С.
pub(crate) fn decode_form_path(repo_root: &Path, form_xml_path: &Path) -> Option<(String, String)> {
    use unicode_normalization::UnicodeNormalization;
    let dir = form_xml_path.strip_prefix(repo_root).ok()?.parent()?;
    // Проверка по диску идёт от корня репозитория: сам `dir` относительный.
    let config_form =
        |dir| form_owner_from_dir(dir).filter(|_| is_config_form_dir(&repo_root.join(dir)));
    let ext_form = (dir.file_name()?.to_str()? == "Ext")
        .then(|| dir.parent().and_then(config_form))
        .flatten();
    let flat_form = config_form(dir);
    let (owner, name) = match (ext_form, flat_form) {
        (Some(nested), Some(flat)) => {
            // `Ext` может быть именем формы. Обе трактовки совпадают по
            // хвосту в редких случаях, поэтому сверяемся с корнем выгрузки.
            let root = sub_root_for_path(repo_root, form_xml_path);
            let within = form_xml_path
                .strip_prefix(root.as_deref().unwrap_or(repo_root))
                .ok()?;
            let flat_depth = if dir.parent()?.file_name()?.to_str()? == "CommonForms" {
                3
            } else {
                5
            };
            if within.components().count() == flat_depth {
                flat
            } else {
                nested
            }
        }
        (nested, flat) => nested.or(flat)?,
    };
    Some((owner.nfc().collect(), name.nfc().collect()))
}

/// Форма объекта конфигурации. Формы внешних обработок ведёт свой слой, под своими
/// именами. Форма вне папок видов ничья и тогда, когда описание обработки удалено:
/// иначе ответ зависел бы от порядка правок. `dir` — полный путь к папке формы.
pub(crate) fn is_config_form_dir(dir: &Path) -> bool {
    let name = |path: &Path| path.file_name().and_then(|s| s.to_str()).map(str::to_owned);
    let Some(container) = dir.parent() else {
        return false;
    };
    if name(container).as_deref() == Some("CommonForms") {
        return true;
    }
    let Some(object) = container.parent() else {
        return false;
    };
    let folder = object.parent().and_then(name).unwrap_or_default();
    let known = ALL_OBJECT_FOLDERS.iter().any(|(kind, _)| *kind == folder)
        // Таблицы и кубы внешнего источника лежат внутри него.
        || object.components().any(|part| part.as_os_str() == "ExternalDataSources");
    known && !super::is_external_object_dir(object)
}

/// Владелец и имя по самой папке формы, без поиска совпадений выше по пути.
pub(crate) fn form_owner_from_dir(dir: &Path) -> Option<(String, &str)> {
    let name = dir.file_name()?.to_str()?;
    let container = dir.parent()?;
    let owner = match container.file_name()?.to_str()? {
        "CommonForms" => format!("CommonForms.{name}"),
        "Forms" => {
            let object = container.parent()?;
            let folder = object.parent()?.file_name()?.to_str()?;
            let object = object.file_name()?.to_str()?;
            format!("{folder}.{object}")
        }
        _ => return None,
    };
    Some((owner, name))
}

/// Ближайший предок пути (в пределах `repo_root`), содержащий `Configuration.xml`
/// — sub-config, которому принадлежит файл. Нужен точечным веткам, чтобы взять
/// `extension_name`/`config_version` без полного обхода репо. `None`, если ни у
/// одного предка (вплоть до `repo_root`) нет `Configuration.xml`.
pub(crate) fn sub_root_for_path(repo_root: &Path, path: &Path) -> Option<std::path::PathBuf> {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir.join("Configuration.xml").is_file() && !super::is_unpacked_area(dir) {
            return Some(dir.to_path_buf());
        }
        if dir == repo_root {
            break;
        }
        cur = dir.parent();
    }
    None
}

/// `extension_name` для записи в `metadata_modules` — относительный путь
/// от корня репо до sub-config. Пустая строка для случая когда
/// Configuration.xml лежит в самом корне (single-config выгрузка) или
/// для `base/` (рассматриваем base как «не-расширение», чтобы агенты
/// фильтровали отдельно `extension_name = ''` для основного).
pub(crate) fn compute_extension_name(repo_root: &Path, sub_root: &Path) -> String {
    if sub_root == repo_root {
        return String::new();
    }
    let rel = match sub_root.strip_prefix(repo_root) {
        Ok(r) => r,
        Err(_) => return String::new(),
    };
    let s = rel.to_string_lossy().replace('\\', "/");
    // base/ — это не расширение, оставляем пустую строку.
    if s == "base" {
        return String::new();
    }
    s
}

/// В каких областях может лежать описание объекта. Каждая папка читается один
/// раз: без этого [`object_sub_config`] искал каждый объект расширения во всех
/// областях, а [`equivalent_path`] при промахе перечитывал папку целиком.
///
/// Это только предварительный отбор: регистр здесь не различается (в Windows и
/// macOS файл находится в любом), а точное имя проверяет сам поиск.
pub(crate) struct ObjectCopies<'a> {
    roots: &'a [std::path::PathBuf],
    /// Папка типа → имя файла без регистра → области в исходном порядке.
    folders: std::collections::HashMap<
        &'static str,
        std::collections::HashMap<String, Vec<&'a std::path::PathBuf>>,
    >,
}

impl<'a> ObjectCopies<'a> {
    pub(crate) fn new(roots: &'a [std::path::PathBuf]) -> Self {
        Self {
            roots,
            folders: std::collections::HashMap::new(),
        }
    }

    pub(crate) fn roots(&mut self, folder: &'static str, stem: &str) -> &[&'a std::path::PathBuf] {
        use unicode_normalization::UnicodeNormalization;
        let fold = |name: &str| name.nfc().collect::<String>().to_lowercase();
        let roots = self.roots;
        let files = self.folders.entry(folder).or_insert_with(|| {
            let mut files: std::collections::HashMap<String, Vec<&'a std::path::PathBuf>> =
                std::collections::HashMap::new();
            for root in roots {
                let Ok(entries) = std::fs::read_dir(root.join(folder)) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        let known = files.entry(fold(name)).or_default();
                        // Две записи одной папки могут совпасть без учёта регистра.
                        if known.last() != Some(&root) {
                            known.push(root);
                        }
                    }
                }
            }
            files
        });
        files
            .get(&fold(&format!("{stem}.xml")))
            .map_or(&[], Vec::as_slice)
    }
}

/// Владелец объекта (`metadata_objects.sub_config`) по фактическим копиям
/// объекта во ВСЕХ sub-config'ах (base-first). Тем же правилом, что пофайловый
/// `upsert_metadata_object` ([`is_own_extension_object`]): копия в базовой
/// области или заимствованная (`Adopted`) → владелец база (`''`); собственный
/// объект расширения → путь области-расширения. Нужен полному
/// проходу (`index_metadata_objects`), который иначе писал бы `sub_config=''`
/// всем подряд (расхождение с инкрементом).
///
/// `folder` — папка выгрузки объекта (`Catalogs`), `stem` — имя файла без
/// `.xml`. Отсутствие копий на диске → `''` (строка перечня без владельца).
pub(crate) fn object_sub_config(
    repo_root: &Path,
    roots: &[&std::path::PathBuf],
    folder: &str,
    stem: &str,
) -> String {
    let mut owner = String::new();
    let mut owner_is_base = false;
    for sub_root in roots {
        if owner_is_base {
            break;
        }
        let Some(cand) = equivalent_path(&sub_root.join(folder).join(format!("{}.xml", stem)))
        else {
            continue;
        };
        if !cand.is_file() {
            continue;
        }
        let content = match crate::xml::read_text(&cand) {
            Ok(c) => c,
            Err(_) => continue,
        };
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
    owner
}

/// Число строк в таблице, записанное в `sqlite_stat1` на момент последнего
/// `ANALYZE` (первый токен колонки `stat`). `None` — статистики нет (таблицу
/// ни разу не анализировали, либо самой `sqlite_stat1` ещё нет).
///
/// Берём максимум по всем строкам таблицы, а не первую попавшуюся: в
/// `sqlite_stat1` лежит по строке на КАЖДЫЙ индекс, и первое число в `stat` —
/// это число записей в конкретном индексе. У частичного индекса оно меньше
/// числа строк таблицы: `idx_pcg_callee_key` хранит только рёбра с известным
/// адресом цели (~⅔ строк), `idx_pcg_call_type_nd` — только НЕ-direct рёбра.
/// `LIMIT 1` отдавал такое заниженное число, и `stats_drifted` находил дрейф
/// ≥1.5× на неизменных данных — полный `ANALYZE` запускался после каждой правки
/// `.bsl` и ничем не помогал (частичный индекс и после него остаётся меньше
/// таблицы). Полный индекс (или автоиндекс) содержит все строки таблицы,
/// поэтому максимум равен `count(*)`.
pub(crate) fn analyzed_row_count(conn: &rusqlite::Connection, table: &str) -> Option<i64> {
    conn.query_row(
        "SELECT max(CAST(stat AS INTEGER)) FROM sqlite_stat1 WHERE tbl = ?1",
        params![table],
        |r| r.get::<_, Option<i64>>(0),
    )
    .ok()
    .flatten()
}

/// Разошлась ли реальная величина таблицы со статистикой настолько, что пора
/// пересчитать `ANALYZE`. Планировщик SQLite меняет план (seek по индексу ↔
/// перебор всех рёбер) при кратном расхождении, поэтому порог — дрейф в 1.5×
/// в любую сторону. Пол `FLOOR`: на мелких таблицах статистика неважна.
pub(crate) fn stats_drifted(current: i64, recorded: Option<i64>) -> bool {
    const FLOOR: i64 = 1000;
    match recorded {
        // Статистики нет: анализируем, только если таблица уже крупная.
        None => current >= FLOOR,
        Some(rec) => {
            if current < FLOOR && rec < FLOOR {
                return false;
            }
            // current ≥ 1.5×rec  ⟺  current*2 ≥ rec*3 (без плавающей точки);
            // current ≤ rec/1.5  ⟺  current*3 ≤ rec*2.
            current * 2 >= rec * 3 || current * 3 <= rec * 2
        }
    }
}

/// Пересчитать `ANALYZE`, если величина графовых таблиц (`data_links`,
/// `proc_call_graph`) разошлась со статистикой в ≥1.5× — иначе рекурсивные
/// обходы `find_data_path` / `find_path_bsl` деградируют (планировщик без свежей
/// `sqlite_stat1` перебирает все рёбра вместо seek). Зовём его лишь при реальном
/// дрейфе, а не на каждый батч, и анализируем только те таблицы, по которым
/// дрейф найден: полный `ANALYZE` по всей БД на базе 5.7 ГБ идёт ~5 с на
/// свободной машине и до минуты под нагрузкой, тогда как две графовые таблицы —
/// ~1.4 с. Остальные таблицы получают свежую статистику от полного `ANALYZE` в
/// конце полной переиндексации (`run_index_extras`).
pub(crate) fn maybe_analyze_graph_tables(conn: &rusqlite::Connection) -> Result<()> {
    let mut drifted: Vec<&str> = Vec::new();
    for table in ["data_links", "proc_call_graph"] {
        let current: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {}", table), [], |r| r.get(0))
            .unwrap_or(0);
        if stats_drifted(current, analyzed_row_count(conn, table)) {
            drifted.push(table);
        }
    }
    if drifted.is_empty() {
        return Ok(());
    }
    let _ = conn.execute("ROLLBACK", []); // ANALYZE не может идти внутри транзакции
    for table in &drifted {
        // Имя таблицы — константа из списка выше, а не пользовательский ввод.
        conn.execute(&format!("ANALYZE {}", table), [])?;
    }
    tracing::info!(
        tables = ?drifted,
        "ANALYZE: статистика графовых таблиц пересчитана (дрейф ≥1.5×)"
    );
    Ok(())
}
