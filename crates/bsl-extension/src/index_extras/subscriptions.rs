//! Shared writers for subscription sources and scoped defined types.
use std::path::Path;

use anyhow::Result;
use rusqlite::{params, Connection};

use super::{note_file_damage, rel_path, RepoScan, ISSUE_SUBSCRIPTION, REPO_DEFAULT};
use crate::xml::event_subscriptions::{parse_source_types, EventSubscription, SourceTypes};

pub(crate) fn subscription_owner(repo_root: &Path, path: &Path) -> String {
    path.parent()
        .and_then(Path::parent)
        .map(|root| rel_path(repo_root, root))
        .unwrap_or_default()
}

/// Отметить повреждённое описание подписки: её могло не оказаться в перечне.
pub(crate) fn note_subscription_damage(
    repo_root: &Path,
    conn: &Connection,
    path: &Path,
) -> rusqlite::Result<()> {
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    note_file_damage(repo_root, conn, path, ISSUE_SUBSCRIPTION, &name)
}

pub(crate) fn insert_event_subscription(
    repo_root: &Path,
    conn: &Connection,
    path: &Path,
    sub: &EventSubscription,
) -> Result<()> {
    let owner = subscription_owner(repo_root, path);
    let source_path = rel_path(repo_root, path);
    conn.execute(
        "INSERT INTO event_subscriptions
         (repo,name,event,handler_module,handler_proc,sources_json,owner,source_path,type_sets_json,warnings_json,adopted)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT(repo,owner,name) DO UPDATE SET event=excluded.event,
         handler_module=excluded.handler_module,handler_proc=excluded.handler_proc,
         sources_json=excluded.sources_json,source_path=excluded.source_path,
         type_sets_json=excluded.type_sets_json,warnings_json=excluded.warnings_json,
         adopted=excluded.adopted",
        params![REPO_DEFAULT, sub.name,sub.event,sub.handler_module,sub.handler_proc,
            serde_json::to_string(&sub.sources)?,owner,source_path,
            serde_json::to_string(&sub.type_sets)?,serde_json::to_string(&sub.source_warnings)?,
            sub.adopted],
    )?;
    Ok(())
}

/// Подписка проекта EDT. Проекты идут основой вперёд, поэтому первая запись
/// с этим именем остаётся: повтор из расширения её не заменяет.
pub(crate) fn insert_edt_subscription(
    repo_root: &Path,
    conn: &Connection,
    mdo_path: &Path,
    sub: &EventSubscription,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT OR IGNORE INTO event_subscriptions
         (repo,name,event,handler_module,handler_proc,sources_json,source_path,adopted)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
    )?
    .execute(params![
        REPO_DEFAULT,
        sub.name,
        sub.event,
        sub.handler_module,
        sub.handler_proc,
        serde_json::to_string(&sub.sources)?,
        rel_path(repo_root, mdo_path),
        sub.adopted,
    ])?;
    Ok(())
}

pub(crate) fn index_subscription_defined_types(scan: &RepoScan, conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM subscription_defined_types WHERE repo=?1",
        [REPO_DEFAULT],
    )?;
    for path in &scan.defined_types {
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        // Один повреждённый файл не должен лишать индекс всех подписок (#161).
        // Тип остаётся без состава, а причина доходит до ответа инструмента.
        let types = crate::xml::read_text(path)
            .map_err(anyhow::Error::from)
            .and_then(|content| parse_source_types(&content, "Type"))
            .unwrap_or_else(|e| {
                tracing::warn!("определяемый тип {}: {:#}", path.display(), e);
                SourceTypes {
                    warnings: vec![format!(
                        "определяемый тип {name} не прочитан ({}): {}",
                        rel_path(&scan.repo_root, path),
                        e.root_cause()
                    )],
                    ..SourceTypes::default()
                }
            });
        tx.execute("INSERT INTO subscription_defined_types(repo,owner,name,types_json) VALUES (?1,?2,?3,?4)",
            params![REPO_DEFAULT,subscription_owner(&scan.repo_root,path),name,serde_json::to_string(&types)?])?;
    }
    tx.commit()?;
    Ok(())
}
