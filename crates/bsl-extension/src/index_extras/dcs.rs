//! Разбор макетов «Схема компоновки данных» (СКД) в таблицы `dcs_schemas` /
//! `dcs_datasets` и рёбра `data_links` вида `dcs_query`.
//!
//! Отдельный модуль, а не рост `full_scan.rs`: им пользуются и полный проход
//! (`index_dcs_schemas`), и наблюдатель (точечные `rebuild_dcs_schema` /
//! `delete_dcs_for_*`) — общий разбор путей и записи держим в одном месте.
//!
//! Где лежит содержимое схемы:
//!   * макет объекта, формат Конфигуратора —
//!     `<Вид>/<Объект>/Templates/<Имя>/Ext/Template.<ext>`;
//!   * макет объекта, выгрузка 1C:EDT —
//!     `<src>/<Вид>/<Объект>/Templates/<Имя>/Template.<ext>`;
//!   * общий макет — `CommonTemplates/<Имя>/Ext/Template.<ext>` (Конфигуратор)
//!     либо `<src>/CommonTemplates/<Имя>/Template.<ext>` (EDT).
//!
//! Расширение файла содержимого зависит от вида макета и заранее не известно
//! (у схемы компоновки это `.xml` в Конфигураторе и `.dcs` в EDT), поэтому
//! файл ищется по стему `Template` и опознаётся по корню
//! `xml::dcs::is_dcs_content`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::params;

use crate::code_usages::extract_query_usages;
use crate::xml::dcs::{self, DcsDataSet, DcsNestedSchema, DcsSchema};

use super::common::{like_escape, rel_path, sub_config_roots, REPO_DEFAULT};
use super::full_scan::template_content_in_dir;

/// Вид связей, которые пишет разбор схем компоновки: источник — файл схемы, а не
/// XML объекта-владельца.
pub(crate) const DCS_LINK_KIND: &str = "dcs_query";

/// Крупный макет может быть печатной формой, а не схемой.
const MAX_DCS_BYTES: u64 = 16 * 1024 * 1024;

/// Макет-схема компоновки, подлежащий разбору.
pub(crate) struct DcsTarget {
    /// Полное имя макета как строка перечня: `<Владелец>.Template.<Имя>` для
    /// макета объекта и `CommonTemplate.<Имя>` для общего макета.
    pub(crate) template_full_name: String,
    /// Владелец макета. У общего макета это ОН САМ (`CommonTemplate.<Имя>`) —
    /// см. комментарий таблицы `dcs_schemas`.
    pub(crate) owner_full_name: String,
    /// Абсолютный путь файла содержимого.
    pub(crate) content_abs: PathBuf,
    /// Путь файла содержимого относительно корня репо (`files.path`).
    pub(crate) content_rel: String,
}

/// Разделить полное имя макета на `(владелец, имя макета)`:
///   * `Report.X.Template.Y` → `("Report.X", "Y")`;
///   * `CommonTemplate.Y` → `("CommonTemplate.Y", "Y")` — у общего макета
///     своего объекта-владельца в выгрузке нет, поэтому владельцем записан он
///     сам (то же значение идёт в `from_object` его рёбер `dcs_query`).
pub(crate) fn split_template_full_name(full: &str) -> (String, String) {
    if let Some(rest) = full.strip_prefix("CommonTemplate.") {
        return (full.to_string(), rest.to_string());
    }
    if let Some(idx) = full.find(".Template.") {
        let owner = &full[..idx];
        let name = &full[idx + ".Template.".len()..];
        return (owner.to_string(), name.to_string());
    }
    match full.rfind('.') {
        Some(i) => (full[..i].to_string(), full[i + 1..].to_string()),
        None => (full.to_string(), full.to_string()),
    }
}

/// Вид макета, содержимое которого ищет этот модуль. У общих макетов вида под рукой
/// нет, поэтому найденный файл ещё опознаётся по корню (`is_dcs_content`).
const SCHEMA: Option<&str> = Some("DataCompositionSchema");

/// Пересобрать `dcs_*` общего макета `name` формата Конфигуратора после правки его
/// описания или содержимого (#164). Копия выбирается как в [`dcs_targets`]: первая
/// область, где у макета есть содержимое. Схемы больше нет — строки снимаются.
pub(crate) fn update_dcs_for_common_template(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    roots: &[PathBuf],
    name: &str,
) -> Result<()> {
    let dirs: Vec<PathBuf> = roots
        .iter()
        .map(|root| root.join("CommonTemplates").join(name).join("Ext"))
        .collect();
    update_dcs_for_common_template_in(repo_root, conn, &dirs, name)
}

/// То же для готового списка каталогов содержимого: у выгрузки EDT файл лежит прямо
/// в папке макета, без `Ext`.
pub(crate) fn update_dcs_for_common_template_in(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    dirs: &[PathBuf],
    name: &str,
) -> Result<()> {
    let full_name: String =
        unicode_normalization::UnicodeNormalization::nfc(format!("CommonTemplate.{name}").as_str())
            .collect();
    let known: bool = conn
        .prepare("SELECT 1 FROM metadata_objects WHERE repo = ?1 AND full_name = ?2")?
        .exists(params![REPO_DEFAULT, &full_name])?;
    let content = dirs
        .iter()
        .find_map(|dir| template_content_in_dir(dir, SCHEMA))
        .filter(|_| known);
    let Some(abs) = content else {
        return with_dcs_savepoint(conn, || delete_dcs_for_template(conn, &full_name));
    };
    update_dcs_content(
        conn,
        &DcsTarget {
            template_full_name: full_name.clone(),
            owner_full_name: full_name,
            content_rel: rel_path(repo_root, &abs),
            content_abs: abs,
        },
    )
}

/// Собрать все макеты-схемы компоновки репо: где лежит содержимое каждого.
pub(crate) fn dcs_targets(
    repo_root: &Path,
    edt_srcs: &[PathBuf],
    conn: &rusqlite::Connection,
) -> Vec<DcsTarget> {
    let mut out: Vec<DcsTarget> = Vec::new();

    // (а) макеты объектов: у строки перечня есть паспорт с видом макета и
    // путём содержимого (путь относительный — склеиваем с корнем репо).
    // Выборка забирается целиком в своей области видимости: `MappedRows`
    // держит заимствование `Statement`, и жить дольше него не может.
    let mut passports: Vec<(String, Option<String>)> = Vec::new();
    {
        let mut stmt = match conn.prepare(
            "SELECT full_name, attributes_json FROM metadata_objects \
             WHERE repo = ?1 AND meta_type = 'Template'",
        ) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("dcs targets: {}", e);
                return out;
            }
        };
        match stmt.query_map(params![REPO_DEFAULT], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        }) {
            Ok(rows) => passports.extend(rows.flatten()),
            Err(e) => {
                tracing::warn!("dcs targets: {}", e);
                return out;
            }
        };
        // Точка с запятой выше не лишняя: хвостовое выражение блока продлило бы
        // жизнь временного `MappedRows` за пределы блока — дольше `stmt`.
    }
    for (full_name, json) in passports {
        let Some(json) = json else { continue };
        let Ok(p) = serde_json::from_str::<serde_json::Value>(&json) else {
            continue;
        };
        if p.get("template_type").and_then(|v| v.as_str()) != Some("DataCompositionSchema") {
            continue;
        }
        let Some(rel) = p.get("content_file").and_then(|v| v.as_str()) else {
            continue;
        };
        let (owner, _name) = split_template_full_name(&full_name);
        out.push(DcsTarget {
            template_full_name: full_name,
            owner_full_name: owner,
            content_abs: repo_root.join(rel),
            content_rel: rel.to_string(),
        });
    }

    // (б) общие макеты: паспорта с видом макета у них нет (путь
    // `CommonTemplates/<Имя>` не привязан к объекту), поэтому содержимое ищем
    // по раскладке выгрузки и опознаём по корню файла. Вид макета из пути не
    // виден — ровно для этого и нужен `is_dcs_content`.
    let mut common: Vec<(String, String)> = Vec::new();
    {
        let mut stmt = match conn.prepare(
            "SELECT full_name, name FROM metadata_objects \
             WHERE repo = ?1 AND meta_type = 'CommonTemplate'",
        ) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("dcs targets: {}", e);
                return out;
            }
        };
        if let Ok(rows) = stmt.query_map(params![REPO_DEFAULT], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) {
            for row in rows.flatten() {
                common.push(row);
            }
        };
    }

    if !common.is_empty() {
        let roots = sub_config_roots(repo_root);
        for (full_name, name) in common {
            let mut candidates: Vec<PathBuf> = Vec::new();
            for src in edt_srcs {
                candidates.push(src.join("CommonTemplates").join(&name));
            }
            for root in &roots {
                candidates.push(root.join("CommonTemplates").join(&name).join("Ext"));
            }
            let Some(abs) = candidates
                .iter()
                .map(|dir| dir.as_path())
                .find_map(|dir| template_content_in_dir(dir, SCHEMA))
            else {
                continue;
            };
            let Ok(text) = crate::xml::read_text(&abs) else {
                continue;
            };
            if !dcs::is_dcs_content(&text) {
                continue;
            }
            let rel = rel_path(repo_root, &abs);
            out.push(DcsTarget {
                template_full_name: full_name.clone(),
                owner_full_name: full_name,
                content_abs: abs,
                content_rel: rel,
            });
        }
    }

    out
}

/// Пересобрать строки одной схемы компоновки: снести прежние строки и рёбра
/// этой схемы, разобрать файл заново и записать. Возвращает
/// `(число наборов, число рёбер)`. Точка сохранения защищает и одиночную
/// запись, и запись внутри транзакции вызывающего.
///
/// Файл больше 16 МБ, нечитаемый или неразборный → предупреждение и `(0, 0)`:
/// ошибка одной схемы не должна ронять весь проход.
pub(crate) fn rebuild_dcs_schema(
    conn: &rusqlite::Connection,
    target: &DcsTarget,
) -> Result<(usize, usize)> {
    let meta = match std::fs::metadata(&target.content_abs) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(
                "dcs {}: {} ({})",
                target.template_full_name,
                e,
                target.content_abs.display()
            );
            return Ok((0, 0));
        }
    };
    if meta.len() > MAX_DCS_BYTES {
        tracing::warn!(
            "dcs {}: файл {} байт превышает предел {} — пропущен",
            target.template_full_name,
            meta.len(),
            MAX_DCS_BYTES
        );
        return Ok((0, 0));
    }
    let content = match crate::xml::read_text(&target.content_abs) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                "dcs {}: {} ({})",
                target.template_full_name,
                e,
                target.content_abs.display()
            );
            return Ok((0, 0));
        }
    };
    let schema = match dcs::parse_dcs(&content) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("dcs {}: {}", target.template_full_name, e);
            return Ok((0, 0));
        }
    };

    with_dcs_savepoint(conn, || write_dcs_schema(conn, target, &schema))
}

/// Обновить схему по событию на файле содержимого. Повреждённый файл схемы не даёт,
/// как и в полном проходе: прежняя уже не соответствует диску. При сбое чтения или
/// записи прежняя схема целиком остаётся в индексе.
pub(crate) fn update_dcs_content(conn: &rusqlite::Connection, target: &DcsTarget) -> Result<()> {
    let content = match std::fs::metadata(&target.content_abs) {
        Ok(metadata) if metadata.len() <= MAX_DCS_BYTES => {
            match crate::xml::read_text(&target.content_abs) {
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    tracing::warn!("dcs {}: {}", target.content_abs.display(), e);
                    String::new()
                }
                other => other?,
            }
        }
        Ok(_) => String::new(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let schema = if dcs::is_dcs_content(&content) {
        dcs::parse_dcs(&content)
            .map_err(|e| tracing::warn!("dcs {}: {}", target.template_full_name, e))
            .ok()
    } else {
        None
    };
    with_dcs_savepoint(conn, || match &schema {
        Some(schema) => write_dcs_schema(conn, target, schema).map(|_| ()),
        None => delete_dcs_for_template(conn, &target.template_full_name),
    })
}

/// Восстановить схемы, которые старая запись оборвала между наборами и
/// строкой схемы. Здоровые макеты и остальной индекс не перестраиваем.
pub(crate) fn repair_partial_dcs_schemas(
    repo_root: &Path,
    conn: &rusqlite::Connection,
) -> Result<()> {
    let tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_schema WHERE name IN ('dcs_schemas', 'dcs_datasets')",
        [],
        |row| row.get(0),
    )?;
    if tables != 2 {
        return Ok(());
    }
    let mut broken = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT d.template_full_name FROM dcs_datasets d
             WHERE d.repo = ?1 AND NOT EXISTS (
               SELECT 1 FROM dcs_schemas s
               WHERE s.repo = d.repo AND s.template_full_name = d.template_full_name
             )",
        )?;
        let rows = stmt.query_map([REPO_DEFAULT], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<BTreeSet<_>>>()?
    };
    if broken.is_empty() {
        return Ok(());
    }
    let edt_srcs = super::edt_srcs_known(repo_root, conn);
    for target in dcs_targets(repo_root, &edt_srcs, conn) {
        if broken.remove(&target.template_full_name) {
            update_dcs_content(conn, &target)?;
        }
    }
    for name in broken {
        with_dcs_savepoint(conn, || delete_dcs_for_template(conn, &name))?;
    }
    Ok(())
}

fn with_dcs_savepoint<T>(
    conn: &rusqlite::Connection,
    write: impl FnOnce() -> Result<T>,
) -> Result<T> {
    conn.execute_batch("SAVEPOINT write_dcs")?;
    let outcome = write().and_then(|value| {
        conn.execute_batch("RELEASE write_dcs")?;
        Ok(value)
    });
    if outcome.is_err() {
        if let Err(error) = conn.execute_batch("ROLLBACK TO write_dcs; RELEASE write_dcs") {
            tracing::warn!("откат записи СКД не удался: {}", error);
        }
    }
    outcome
}

fn write_dcs_schema(
    conn: &rusqlite::Connection,
    target: &DcsTarget,
    schema: &DcsSchema,
) -> Result<(usize, usize)> {
    delete_dcs_for_template(conn, &target.template_full_name)?;
    let (datasets_count, fields_total) = {
        let mut ins = conn.prepare(
            "INSERT INTO dcs_datasets \
             (repo, template_full_name, data_set_name, kind, data_source, object_name, \
              query_text, fields_json, parent_set, parent_id, nested_schema) \
              VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        let root = insert_datasets(
            &mut ins,
            &target.template_full_name,
            &schema.data_sets,
            "",
            None,
            "",
        )?;
        // Наборы вложенных схем — те же строки с путём вложенной схемы в
        // `nested_schema`; в счётчики корня (`data_sets_count`) не входят.
        insert_nested_datasets(
            &mut ins,
            &target.template_full_name,
            &schema.nested_schemas,
            "",
        )?;
        root
    };

    let (_, template_name) = split_template_full_name(&target.template_full_name);
    let edges = dcs_query_edges(schema, &template_name);

    conn.execute(
        "INSERT INTO dcs_schemas \
         (repo, template_full_name, owner_full_name, title, content_file, data_sets_json, \
          links_json, calculated_fields_json, totals_json, parameters_json, variants_json, \
          templates_count, data_sets_count, fields_count, links_count, calculated_fields_count, \
          totals_count, parameters_count, variants_count, nested_schemas_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
        params![
            REPO_DEFAULT,
            &target.template_full_name,
            &target.owner_full_name,
            &schema.title,
            &target.content_rel,
            &serde_json::to_string(&strip_queries(&schema.data_sets))?,
            &serde_json::to_string(&schema.links)?,
            &serde_json::to_string(&schema.calculated_fields)?,
            &serde_json::to_string(&schema.totals)?,
            &serde_json::to_string(&schema.parameters)?,
            &serde_json::to_string(&schema.variants)?,
            schema.templates_count as i64,
            datasets_count as i64,
            fields_total as i64,
            schema.links.len() as i64,
            schema.calculated_fields.len() as i64,
            schema.totals.len() as i64,
            schema.parameters.len() as i64,
            schema.variants.len() as i64,
            &serde_json::to_string(&strip_nested_queries(&schema.nested_schemas))?,
        ],
    )?;

    // Рёбра «макет читает объект»: `to_object_key` заполняем в ТОМ ЖЕ INSERT
    // (как в остальных точках записи `data_links`) — отдельный backfill не
    // нужен, а инструменты реверс-поиска ждут заполненный ключ.
    let mut edge_count = 0usize;
    {
        let mut ins = conn.prepare(
            "INSERT OR IGNORE INTO data_links \
             (repo, from_object, from_path, to_object, link_kind, is_composite, is_universal, \
              to_object_key) \
             VALUES (?1, ?2, ?3, ?4, 'dcs_query', 0, 0, ?5)",
        )?;
        for (from_path, to_object) in &edges {
            ins.execute(params![
                REPO_DEFAULT,
                &target.owner_full_name,
                from_path,
                to_object,
                &to_object.to_lowercase(),
            ])?;
            edge_count += 1;
        }
    }

    Ok((datasets_count, edge_count))
}

/// Записать наборы в порядке XML; дочерние наборы ссылаются на строку
/// объединения, даже если на том же уровне есть одноимённое объединение.
/// `nested_schema` — путь вложенной схемы через точку (`''` у корня).
fn insert_datasets(
    ins: &mut rusqlite::Statement<'_>,
    template: &str,
    sets: &[DcsDataSet],
    parent_name: &str,
    parent_id: Option<i64>,
    nested_schema: &str,
) -> Result<(usize, usize)> {
    let mut count = 0;
    let mut fields = 0;
    for ds in sets {
        let fields_json = serde_json::to_string(&ds.fields)?;
        let id = ins.insert(params![
            REPO_DEFAULT,
            template,
            &ds.name,
            &ds.kind,
            &ds.data_source,
            &ds.object_name,
            &ds.query,
            fields_json,
            parent_name,
            parent_id,
            nested_schema
        ])?;
        let (children, child_fields) =
            insert_datasets(ins, template, &ds.items, &ds.name, Some(id), nested_schema)?;
        count += 1 + children;
        fields += ds.fields.len() + child_fields;
    }
    Ok((count, fields))
}

/// Наборы вложенных схем на любой глубине, каждый — с путём своей схемы.
fn insert_nested_datasets(
    ins: &mut rusqlite::Statement<'_>,
    template: &str,
    nested: &[DcsNestedSchema],
    parent_path: &str,
) -> Result<()> {
    for n in nested {
        let path = nested_path(parent_path, &n.name);
        insert_datasets(ins, template, &n.schema.data_sets, "", None, &path)?;
        insert_nested_datasets(ins, template, &n.schema.nested_schemas, &path)?;
    }
    Ok(())
}

/// Путь вложенной схемы: имена от корня через точку.
fn nested_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}.{name}")
    }
}

/// Копия наборов БЕЗ текстов запросов: в `dcs_schemas.data_sets_json` тексты
/// не дублируются (они живут только в `dcs_datasets.query_text`).
fn strip_queries(sets: &[DcsDataSet]) -> Vec<DcsDataSet> {
    sets.iter()
        .map(|ds| {
            let mut c = ds.clone();
            c.query = None;
            c.items = strip_queries(&ds.items);
            c
        })
        .collect()
}

/// Вложенные схемы для `dcs_schemas.nested_schemas_json`: наборы без текстов
/// запросов, как у корня.
fn strip_nested_queries(nested: &[DcsNestedSchema]) -> Vec<DcsNestedSchema> {
    nested
        .iter()
        .map(|n| {
            let mut c = n.clone();
            c.schema.data_sets = strip_queries(&n.schema.data_sets);
            c.schema.nested_schemas = strip_nested_queries(&n.schema.nested_schemas);
            c
        })
        .collect()
}

/// Рёбра «макет читает объект»: рекурсивно по наборам (включая `items`
/// объединений и наборы вложенных схем) — `extract_query_usages` по тексту
/// запроса, `from_path` = `«<ИмяМакета>.<ИмяНабора>»`, у вложенной схемы —
/// `«<ИмяМакета>.<ПутьВложеннойСхемы>.<ИмяНабора>»`, `to_object` = найденный
/// объект. `BTreeSet` даёт схлопывание дублей (один объект в разных строках
/// запроса — одно ребро).
fn dcs_query_edges(schema: &DcsSchema, template_name: &str) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    collect_edges(&schema.data_sets, template_name, &mut out);
    collect_nested_edges(&schema.nested_schemas, template_name, &mut out);
    out
}

fn collect_nested_edges(
    nested: &[DcsNestedSchema],
    prefix: &str,
    out: &mut BTreeSet<(String, String)>,
) {
    for n in nested {
        let path = nested_path(prefix, &n.name);
        collect_edges(&n.schema.data_sets, &path, out);
        collect_nested_edges(&n.schema.nested_schemas, &path, out);
    }
}

fn collect_edges(sets: &[DcsDataSet], prefix: &str, out: &mut BTreeSet<(String, String)>) {
    for ds in sets {
        if let Some(q) = &ds.query {
            let from_path = format!("{}.{}", prefix, ds.name);
            for u in extract_query_usages(q) {
                out.insert((from_path.clone(), u.object_ref));
            }
        }
        collect_edges(&ds.items, prefix, out);
    }
}

/// Снести строки одной схемы и её рёбра `dcs_query` по полному имени макета.
pub(crate) fn delete_dcs_for_template(
    conn: &rusqlite::Connection,
    template_full_name: &str,
) -> Result<()> {
    let (owner, name) = split_template_full_name(template_full_name);
    conn.execute(
        "DELETE FROM dcs_schemas WHERE repo = ?1 AND template_full_name = ?2",
        params![REPO_DEFAULT, template_full_name],
    )?;
    conn.execute(
        "DELETE FROM dcs_datasets WHERE repo = ?1 AND template_full_name = ?2",
        params![REPO_DEFAULT, template_full_name],
    )?;
    conn.execute(
        "DELETE FROM data_links \
         WHERE repo = ?1 AND link_kind = 'dcs_query' AND from_object = ?2 \
           AND (from_path = ?3 OR from_path LIKE ?4 ESCAPE '\\')",
        params![
            REPO_DEFAULT,
            &owner,
            &name,
            format!("{}.%", like_escape(&name))
        ],
    )?;
    Ok(())
}

/// Снести строки `dcs_*` объекта-владельца (или самого общего макета).
/// Рёбра `dcs_query` не трогаем: для EDT их уносит вызывающий вместе со всеми
/// связями объекта — там схемы описаны в его же `.mdo`.
pub(crate) fn delete_dcs_for_owner(
    conn: &rusqlite::Connection,
    owner_full_name: &str,
) -> Result<()> {
    let like = format!("{}.Template.%", like_escape(owner_full_name));
    conn.execute(
        "DELETE FROM dcs_schemas \
         WHERE repo = ?1 AND (owner_full_name = ?2 OR template_full_name LIKE ?3 ESCAPE '\\')",
        params![REPO_DEFAULT, owner_full_name, &like],
    )?;
    conn.execute(
        "DELETE FROM dcs_datasets \
         WHERE repo = ?1 AND (template_full_name = ?2 OR template_full_name LIKE ?3 ESCAPE '\\')",
        params![REPO_DEFAULT, owner_full_name, &like],
    )?;
    Ok(())
}

/// Фаза полного прохода: пересобрать `dcs_schemas` / `dcs_datasets` и рёбра
/// `dcs_query` всего репо. Идемпотентно (DELETE repo + полный пересбор).
pub(crate) fn index_dcs_schemas(
    repo_root: &Path,
    edt_srcs: &[PathBuf],
    conn: &rusqlite::Connection,
) -> Result<()> {
    let _ = conn.execute("ROLLBACK", []);
    let tx = conn.unchecked_transaction()?;
    conn.execute(
        "DELETE FROM dcs_schemas WHERE repo = ?1",
        params![REPO_DEFAULT],
    )?;
    conn.execute(
        "DELETE FROM dcs_datasets WHERE repo = ?1",
        params![REPO_DEFAULT],
    )?;
    conn.execute(
        "DELETE FROM data_links WHERE repo = ?1 AND link_kind = 'dcs_query'",
        params![REPO_DEFAULT],
    )?;

    let targets = dcs_targets(repo_root, edt_srcs, conn);
    let mut sets = 0usize;
    let mut edges = 0usize;
    for t in &targets {
        match rebuild_dcs_schema(conn, t) {
            Ok((s, e)) => {
                sets += s;
                edges += e;
            }
            Err(e) => tracing::warn!("dcs {}: {}", t.template_full_name, e),
        }
    }
    let schemas: i64 = conn.query_row(
        "SELECT COUNT(*) FROM dcs_schemas WHERE repo = ?1",
        params![REPO_DEFAULT],
        |r| r.get(0),
    )?;
    tx.commit()?;

    code_index_core::logging::stage_detail(code_index_core::logging::plural(
        schemas as u64,
        "схема",
        "схемы",
        "схем",
    ));
    tracing::info!(
        "dcs_schemas: {} схем, {} наборов, {} рёбер",
        schemas,
        sets,
        edges
    );
    Ok(())
}

/// Вид макета из описания формата Конфигуратора (`<TemplateType>…</TemplateType>`).
fn config_template_type(content: &str) -> Option<String> {
    let open = content.find("<TemplateType")?;
    let after = content[open..].find('>')? + open;
    let end = content[after..].find("</TemplateType>")? + after;
    let t = content[after + 1..end].trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// Пересобрать `dcs_*` макета формата Конфигуратора по пути его ОПИСАНИЯ
/// (`<Вид>/<Объект>/Templates/<Имя>.xml`), если макет — схема компоновки и
/// файл содержимого на месте. Файла нет или макет другого вида — no-op.
///
/// Описание макета читаем сами: паспорт в перечне (`attributes_json`) несёт
/// вид и путь содержимого, но к моменту вызова строки паспорта могло ещё не
/// быть (вставка идёт следом), а снос `dcs_*` обязан произойти в любом случае.
pub(crate) fn rebuild_dcs_for_config_descriptor(
    repo_root: &Path,
    conn: &rusqlite::Connection,
    descriptor: &Path,
    template_full_name: &str,
) -> Result<()> {
    let Ok(content) = crate::xml::read_text(descriptor) else {
        return Ok(());
    };
    if config_template_type(&content).as_deref() != Some("DataCompositionSchema") {
        return Ok(());
    }
    let (Some(dir), Some(stem)) = (
        descriptor.parent(),
        descriptor.file_stem().and_then(|s| s.to_str()),
    ) else {
        return Ok(());
    };
    let Some(abs) = template_content_in_dir(&dir.join(stem).join("Ext"), SCHEMA) else {
        return Ok(());
    };
    let (owner, _name) = split_template_full_name(template_full_name);
    let target = DcsTarget {
        template_full_name: template_full_name.to_string(),
        owner_full_name: owner,
        content_rel: rel_path(repo_root, &abs),
        content_abs: abs,
    };
    rebuild_dcs_schema(conn, &target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_dataset_table_migrates_without_losing_rows() {
        let storage = code_index_core::storage::Storage::open_in_memory().unwrap();
        let conn = storage.conn();
        conn.execute_batch(
            "CREATE TABLE dcs_datasets (
               id INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL, template_full_name TEXT NOT NULL,
               data_set_name TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'query', data_source TEXT,
               object_name TEXT, query_text TEXT, fields_json TEXT, parent_set TEXT NOT NULL DEFAULT '',
               UNIQUE(repo, template_full_name, data_set_name, parent_set)
             );
             INSERT INTO dcs_datasets (id, repo, template_full_name, data_set_name, query_text)
             VALUES (17, 'default', 'Report.Test.Template.Schema', 'Repeated', 'select previous');",
        )
        .unwrap();

        for _ in 0..2 {
            crate::schema::migrate_extensions(conn).unwrap();
        }
        let preserved = conn
            .query_row(
                "SELECT id, query_text, parent_id FROM dcs_datasets",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(preserved, (17, "select previous".to_string(), None));
        conn.execute(
            "INSERT INTO dcs_datasets (repo, template_full_name, data_set_name)
             VALUES ('default', 'Report.Test.Template.Schema', 'Repeated')",
            [],
        )
        .unwrap();
        let owners: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dcs_datasets WHERE nested_schema = ''",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owners, 2, "старые строки после миграции — корневые");
    }

    #[test]
    fn rebuild_preserves_repeated_dataset_names_and_rolls_back_on_insert_error() {
        let storage = code_index_core::storage::Storage::open_in_memory().unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        let conn = storage.conn();
        let target = DcsTarget {
            template_full_name: "Report.Test.Template.Schema".into(),
            owner_full_name: "Report.Test".into(),
            content_abs: "Template.xml".into(),
            content_rel: "Template.xml".into(),
        };
        let union = |query: &str| DcsDataSet {
            name: "Repeated".into(),
            kind: "union".into(),
            items: vec![DcsDataSet {
                name: "Item".into(),
                kind: "query".into(),
                query: Some(query.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let old = DcsSchema {
            data_sets: vec![
                union("ВЫБРАТЬ X ИЗ Справочник.Первый"),
                union("ВЫБРАТЬ X ИЗ Справочник.Второй"),
            ],
            ..Default::default()
        };
        assert_eq!(
            with_dcs_savepoint(conn, || write_dcs_schema(conn, &target, &old)).unwrap(),
            (4, 2)
        );
        let rows = |sql: &str| -> Vec<String> {
            conn.prepare(sql)
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let parents = rows("SELECT CAST(parent_id AS TEXT) FROM dcs_datasets WHERE parent_id IS NOT NULL ORDER BY id");
        assert_eq!(parents.len(), 2);
        assert_ne!(parents[0], parents[1]);
        let query_sql =
            "SELECT query_text FROM dcs_datasets WHERE query_text IS NOT NULL ORDER BY id";
        let previous = rows(query_sql);
        conn.execute_batch(
            "CREATE TRIGGER reject_dcs_schema BEFORE INSERT ON dcs_schemas
             BEGIN SELECT RAISE(ABORT, 'regression: reject schema row'); END;",
        )
        .unwrap();
        let replacement = DcsSchema {
            data_sets: vec![union("ВЫБРАТЬ X ИЗ Справочник.Третий")],
            ..Default::default()
        };
        let error =
            with_dcs_savepoint(conn, || write_dcs_schema(conn, &target, &replacement)).unwrap_err();
        assert!(error.to_string().contains("reject schema row"));
        assert_eq!(rows(query_sql), previous);
        assert_eq!(
            rows("SELECT CAST(data_sets_count AS TEXT) FROM dcs_schemas"),
            ["4"]
        );
        assert_eq!(
            rows(
                "SELECT to_object FROM data_links WHERE link_kind = 'dcs_query' ORDER BY to_object"
            ),
            ["Catalog.Второй", "Catalog.Первый"]
        );
    }

    /// Наборы вложенных схем пишутся с путём своей схемы, одноимённые наборы
    /// разных вложений дают разные строки и разные `from_path` рёбер, счётчики
    /// корня вложенные наборы не включают.
    #[test]
    fn nested_schema_datasets_keep_owner_and_edges() {
        let storage = code_index_core::storage::Storage::open_in_memory().unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        let conn = storage.conn();
        let target = DcsTarget {
            template_full_name: "Report.Test.Template.Schema".into(),
            owner_full_name: "Report.Test".into(),
            content_abs: "Template.xml".into(),
            content_rel: "Template.xml".into(),
        };
        let query_set = |name: &str, query: &str| DcsDataSet {
            name: name.into(),
            kind: "query".into(),
            query: Some(query.into()),
            ..Default::default()
        };
        let nested =
            |name: &str, sets: Vec<DcsDataSet>, inner: Vec<DcsNestedSchema>| DcsNestedSchema {
                name: name.into(),
                title: None,
                schema: DcsSchema {
                    data_sets: sets,
                    nested_schemas: inner,
                    ..Default::default()
                },
            };
        let schema = DcsSchema {
            data_sets: vec![query_set("Root", "ВЫБРАТЬ 1 ИЗ Справочник.Корень")],
            nested_schemas: vec![
                nested(
                    "First",
                    vec![query_set("Set", "ВЫБРАТЬ 1 ИЗ Справочник.Первый")],
                    vec![nested(
                        "Deep",
                        vec![query_set("Set", "ВЫБРАТЬ 1 ИЗ Документ.Глубокий")],
                        Vec::new(),
                    )],
                ),
                nested(
                    "Second",
                    vec![query_set("Set", "ВЫБРАТЬ 1 ИЗ Справочник.Второй")],
                    Vec::new(),
                ),
            ],
            ..Default::default()
        };
        let (sets, edges) =
            with_dcs_savepoint(conn, || write_dcs_schema(conn, &target, &schema)).unwrap();
        assert_eq!(sets, 1, "счётчик корня без вложенных наборов");
        assert_eq!(edges, 4);
        let rows = |sql: &str| -> Vec<String> {
            conn.prepare(sql)
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(
            rows("SELECT nested_schema || '|' || data_set_name FROM dcs_datasets ORDER BY id"),
            ["|Root", "First|Set", "First.Deep|Set", "Second|Set"]
        );
        assert_eq!(
            rows(
                "SELECT from_path || '>' || to_object FROM data_links \
                 WHERE link_kind = 'dcs_query' ORDER BY from_path"
            ),
            [
                "Schema.First.Deep.Set>Document.Глубокий",
                "Schema.First.Set>Catalog.Первый",
                "Schema.Root>Catalog.Корень",
                "Schema.Second.Set>Catalog.Второй",
            ]
        );
        let json = rows("SELECT nested_schemas_json FROM dcs_schemas");
        let value: serde_json::Value = serde_json::from_str(&json[0]).unwrap();
        assert_eq!(value[0]["name"], "First");
        assert_eq!(value[0]["schema"]["nested_schemas"][0]["name"], "Deep");
        assert!(
            value[0]["schema"]["data_sets"][0].get("query").is_none(),
            "тексты запросов только в dcs_datasets"
        );
        assert_eq!(
            rows("SELECT CAST(data_sets_count AS TEXT) FROM dcs_schemas"),
            ["1"]
        );
        // Удаление схемы уносит и рёбра вложенных наборов.
        delete_dcs_for_template(conn, &target.template_full_name).unwrap();
        assert!(rows("SELECT from_path FROM data_links").is_empty());
        assert!(rows("SELECT data_set_name FROM dcs_datasets").is_empty());
    }

    #[test]
    fn split_template_full_name_object_and_common() {
        assert_eq!(
            split_template_full_name("Report.Отчет.Template.Схема"),
            ("Report.Отчет".to_string(), "Схема".to_string())
        );
        assert_eq!(
            split_template_full_name("CommonTemplate.ОбщаяСхема"),
            (
                "CommonTemplate.ОбщаяСхема".to_string(),
                "ОбщаяСхема".to_string()
            )
        );
    }
}
