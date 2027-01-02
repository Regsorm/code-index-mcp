//! Изменённые процедуры по диапазону Git (issue #111).
//!
//! Строки diff сопоставляются с объявлениями ОБЕИХ сторон: старая сторона
//! разбирается из blob ревизии `from`, новая — из blob ревизии `to`, тем же
//! разборщиком, что и при индексации. Индекс для этого не нужен, поэтому
//! ответ верен и для диапазона, который не совпадает с файлами на диске.
//!
//! Обход к точкам входа (по запросу) идёт по графу вызовов ТЕКУЩЕГО индекса:
//! только прямые вызовы с подтверждённым адресом определения и декларативные
//! привязки платформы, которые знает процессор языка. Динамические вызовы в
//! графе не видны, поэтому отсутствие пути недостижимости не доказывает.

use crate::indexer::form_bin::{form_module, is_form_bin, parser_extension};
use std::collections::{BTreeMap, HashSet, VecDeque};

use serde::Serialize;
use serde_json::{json, Value};

use super::{
    collect_changed_files, empty_range, ok_json, pinned_range, positive_limit, put_page,
    resolve_range, GitContext, GitError,
};
use crate::extension::LanguageProcessor;
use crate::mcp::page::PageInfo;
use crate::mcp::RepoEntry;
use crate::parser::ParserRegistry;
use crate::storage::Storage;

const DEFAULT_LIMIT: usize = 100;
const DEFAULT_DEPTH: usize = 3;
const MAX_DEPTH: usize = 6;
/// Потолок узлов обхода к точкам входа на один запрос.
const WALK_NODE_CAP: usize = 500;
/// Сколько изменённых процедур становятся стартовыми узлами обхода.
const WALK_START_CAP: usize = 100;
/// Сколько изменённых файлов разбирается за один запрос: на файл уходит до
/// трёх запусков git и два разбора, а диапазон бывает в тысячи модулей.
const MAX_FILES: usize = if cfg!(test) { 8 } else { 300 };
const ENTRY_POINTS_SHOWN: usize = 50;
const EXAMPLES_SHOWN: usize = 20;

pub(crate) const DYNAMIC_CALLS_NOTE: &str =
    "Граф содержит только прямые вызовы с подтверждённым адресом и \
     декларативные привязки платформы из индекса. Динамические вызовы (Выполнить, Вычислить, \
     вызов по имени из строки, ОбщийМодуль(\"…\") с вычисляемым именем) в нём не видны: \
     отсутствие пути не доказывает, что точка входа недостижима.";

/// Отрезок строк одной стороны diff, 1-based включительно.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    start: usize,
    end: usize,
}

/// Ханк `diff -U0`: пустая сторона (`,0`) отрезка не даёт.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hunk {
    old: Option<Span>,
    new: Option<Span>,
}

fn parse_range(text: &str) -> Option<Option<Span>> {
    let (start, count) = match text.split_once(',') {
        Some((s, c)) => (s.parse::<usize>().ok()?, c.parse::<usize>().ok()?),
        None => (text.parse::<usize>().ok()?, 1),
    };
    Some((count > 0).then(|| Span {
        start,
        end: start + count - 1,
    }))
}

/// Заголовки `@@ -a,b +c,d @@` из `diff -U0`.
fn parse_hunks(patch: &str) -> Vec<Hunk> {
    patch
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("@@ -")?;
            let (ranges, _) = rest.split_once(" @@")?;
            let (old, new) = ranges.split_once(" +")?;
            Some(Hunk {
                old: parse_range(old)?,
                new: parse_range(new)?,
            })
        })
        .collect()
}

/// Объявление процедуры одной стороны diff.
#[derive(Debug, Clone)]
struct Decl {
    name: String,
    qualified_name: Option<String>,
    line_start: usize,
    line_end: usize,
}

impl Decl {
    fn touches(&self, span: Option<Span>) -> bool {
        span.is_some_and(|s| s.start <= self.line_end && self.line_start <= s.end)
    }

    fn changed_lines(&self, span: Option<Span>) -> usize {
        span.filter(|&s| self.touches(Some(s))).map_or(0, |s| {
            s.end.min(self.line_end) - s.start.max(self.line_start) + 1
        })
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
struct ChangedFunction {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    old_path: Option<String>,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    qualified_name: Option<String>,
    /// added | deleted | modified
    change: &'static str,
    changed_lines: usize,
    /// Строки на стороне `to`; у удалённой процедуры их нет.
    #[serde(skip_serializing_if = "Option::is_none")]
    line_start: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line_end: Option<usize>,
    /// Строки на стороне `from`; у добавленной процедуры их нет.
    #[serde(skip_serializing_if = "Option::is_none")]
    old_line_start: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    old_line_end: Option<usize>,
}

/// Изменённые процедуры одного файла и число ханков вне объявлений.
///
/// Объявления сторон сопоставляются по имени (для BSL без учёта регистра) и
/// порядковому номеру среди одноимённых в этом файле. Переименование процедуры
/// выглядит как удаление старого имени и добавление нового: связать их без
/// эвристик сходства тел нельзя, и инструмент этого не делает.
fn map_changes(
    path: &str,
    old_path: Option<&str>,
    old: &[Decl],
    new: &[Decl],
    hunks: &[Hunk],
    fold_case: bool,
) -> (Vec<ChangedFunction>, usize) {
    let key = |d: &Decl| {
        if fold_case {
            d.name.to_lowercase()
        } else {
            d.name.clone()
        }
    };
    let mut slots: BTreeMap<String, (Vec<&Decl>, Vec<&Decl>)> = BTreeMap::new();
    for d in old {
        slots.entry(key(d)).or_default().0.push(d);
    }
    for d in new {
        slots.entry(key(d)).or_default().1.push(d);
    }
    let mut out = Vec::new();
    for (olds, news) in slots.values() {
        for i in 0..olds.len().max(news.len()) {
            let (o, n) = (olds.get(i).copied(), news.get(i).copied());
            let change = match (o, n) {
                (Some(o), Some(n)) => {
                    let touched = hunks.iter().any(|h| o.touches(h.old) || n.touches(h.new));
                    if !touched {
                        continue;
                    }
                    "modified"
                }
                (None, Some(_)) => "added",
                (Some(_), None) => "deleted",
                (None, None) => continue,
            };
            let named = n.or(o).expect("одна из сторон есть");
            out.push(ChangedFunction {
                path: path.to_string(),
                old_path: old_path.map(str::to_string),
                name: named.name.clone(),
                qualified_name: named.qualified_name.clone(),
                change,
                changed_lines: hunks
                    .iter()
                    .map(|h| {
                        o.map_or(0, |d| d.changed_lines(h.old))
                            + n.map_or(0, |d| d.changed_lines(h.new))
                    })
                    .sum(),
                line_start: n.map(|d| d.line_start),
                line_end: n.map(|d| d.line_end),
                old_line_start: o.map(|d| d.line_start),
                old_line_end: o.map(|d| d.line_end),
            });
        }
    }
    let outside = hunks
        .iter()
        .filter(|h| !old.iter().any(|d| d.touches(h.old)) && !new.iter().any(|d| d.touches(h.new)))
        .count();
    out.sort_by_key(|f| (f.line_start.or(f.old_line_start), f.name.clone()));
    (out, outside)
}

/// Текст blob ревизии, у обычной формы — её модуль; `None` — бинарное или
/// недекодируемое содержимое.
pub(super) async fn blob_text(
    ctx: &GitContext,
    rev: &str,
    index_path: &str,
) -> Result<Option<String>, GitError> {
    let out = ctx
        .git(vec![
            "show".into(),
            "--no-textconv".into(),
            format!("{rev}:{}", ctx.repo_path(index_path)),
        ])
        .await?;
    if is_form_bin(std::path::Path::new(index_path)) {
        return Ok(form_module(&out.stdout));
    }
    if out.stdout.iter().take(8000).any(|b| *b == 0) {
        return Ok(None);
    }
    Ok(String::from_utf8(out.stdout).ok())
}

fn declarations(parser: &dyn crate::parser::LanguageParser, text: &str, path: &str) -> Vec<Decl> {
    parser
        .parse_guarded(text, path)
        .map(|parsed| {
            parsed
                .functions
                .into_iter()
                .map(|f| Decl {
                    name: f.name,
                    qualified_name: f.qualified_name,
                    line_start: f.line_start,
                    line_end: f.line_end,
                })
                .collect()
        })
        .unwrap_or_default()
}

pub async fn git_changed_functions(
    entry: &RepoEntry,
    params: crate::mcp::GitChangedFunctionsParams,
) -> String {
    let ctx = match GitContext::discover(&params.repo, entry).await {
        Ok(ctx) => ctx,
        Err(e) => return e.to_json(),
    };
    let limit = match positive_limit(&ctx.alias, params.limit, DEFAULT_LIMIT, "limit") {
        Ok(limit) => limit,
        Err(e) => return e.to_json(),
    };
    let max_depth = match positive_limit(&ctx.alias, params.max_depth, DEFAULT_DEPTH, "max_depth") {
        Ok(depth) => depth.min(MAX_DEPTH),
        Err(e) => return e.to_json(),
    };
    let max_nodes = match positive_limit(&ctx.alias, params.max_nodes, WALK_NODE_CAP, "max_nodes") {
        Ok(nodes) => nodes.min(WALK_NODE_CAP),
        Err(e) => return e.to_json(),
    };
    let (to_rev, from_rev) = match resolve_range(
        &ctx,
        params.from.as_deref(),
        params.to.as_deref(),
        params.tz.as_deref(),
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => return e.to_json(),
    };
    let from_rev = from_rev.unwrap_or_else(|| to_rev.clone());
    let pin = pinned_range(&from_rev, &to_rev);
    let mut response = json!({
        "repo": ctx.alias,
        "from": from_rev,
        "to": to_rev,
        "empty_range": empty_range(&from_rev, &to_rev),
        "limit": limit,
    });
    let mut functions: Vec<ChangedFunction> = Vec::new();
    let mut outside: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    let mut files_examined = 0usize;
    let mut files_total = 0usize;
    let mut missed_mask = None;
    let files_offset = params.files_offset.unwrap_or(0);
    if !empty_range(&from_rev, &to_rev) {
        let files =
            match collect_changed_files(&ctx, &from_rev.resolved_hash, &to_rev.resolved_hash).await
            {
                Ok(files) => files,
                Err(e) => return e.to_json(),
            };
        let path_glob = crate::mcp::path_glob_from_params(params.path_glob.clone(), None);
        let matcher = match path_glob.as_deref() {
            Some(pattern) => match globset::Glob::new(pattern) {
                Ok(glob) => Some(glob.compile_matcher()),
                Err(e) => {
                    return GitError::new(&ctx.alias, format!("некорректный path_glob: {e}"))
                        .to_json()
                }
            },
            None => None,
        };
        let registry = ParserRegistry::new_all();
        let in_range = files.len();
        let files: Vec<_> = files
            .into_iter()
            .filter(|file| matcher.as_ref().is_none_or(|m| file.matches(m)))
            .collect();
        files_total = files.len();
        if let (0, Some(mask)) = (files_total, path_glob.as_deref()) {
            missed_mask = Some(super::mask_hint(mask, in_range));
        }
        for file in files.into_iter().skip(files_offset).take(MAX_FILES) {
            files_examined += 1;
            let path = std::path::Path::new(&file.path);
            let is_form = is_form_bin(path);
            let ext = parser_extension(path);
            let Some(parser) = registry.get_parser(&ext) else {
                skipped.push(json!({"path": file.path, "reason": "нет разборщика процедур"}));
                continue;
            };
            if file.binary && !is_form {
                skipped.push(json!({"path": file.path, "reason": "двоичное содержимое"}));
                continue;
            }
            // Копия сравнивается не с источником, а с пустым файлом: в диапазоне
            // она появилась целиком.
            let added = matches!(file.status.as_str(), "A" | "C");
            let old_path = if file.status == "R" {
                file.old_path.clone()
            } else {
                None
            };
            let old_text = if added {
                Some(String::new())
            } else {
                let source = old_path.as_deref().unwrap_or(&file.path);
                match blob_text(&ctx, &from_rev.resolved_hash, source).await {
                    Ok(text) => text,
                    Err(e) => return e.to_json(),
                }
            };
            let new_text = if file.status == "D" {
                Some(String::new())
            } else {
                match blob_text(&ctx, &to_rev.resolved_hash, &file.path).await {
                    Ok(text) => text,
                    Err(e) => return e.to_json(),
                }
            };
            let (Some(old_text), Some(new_text)) = (old_text, new_text) else {
                skipped.push(
                    json!({"path": file.path, "reason": "двоичное или недекодируемое содержимое"}),
                );
                continue;
            };
            let hunks = if added {
                let lines = new_text.lines().count();
                vec![Hunk {
                    old: None,
                    new: (lines > 0).then_some(Span {
                        start: 1,
                        end: lines,
                    }),
                }]
            } else if is_form {
                let old: Vec<&str> = old_text.lines().collect();
                let new: Vec<&str> = new_text.lines().collect();
                let span = |range: std::ops::Range<usize>| {
                    (!range.is_empty()).then(|| Span {
                        start: range.start + 1,
                        end: range.end,
                    })
                };
                super::form_diff::changed_ranges(&old, &new)
                    .into_iter()
                    .map(|(old, new)| Hunk {
                        old: span(old),
                        new: span(new),
                    })
                    .collect()
            } else {
                let mut args = vec![
                    "diff".to_string(),
                    "-U0".to_string(),
                    "--no-ext-diff".to_string(),
                    "--no-textconv".to_string(),
                    "--find-renames".to_string(),
                ];
                if let Some(flag) = ctx.relative_flag() {
                    args.push(flag);
                }
                args.push(from_rev.resolved_hash.clone());
                args.push(to_rev.resolved_hash.clone());
                args.push("--".to_string());
                args.push(format!(":(literal){}", file.path));
                if let Some(old) = &old_path {
                    args.push(format!(":(literal){old}"));
                }
                match ctx.git(args).await {
                    Ok(out) => parse_hunks(&String::from_utf8_lossy(&out.stdout)),
                    Err(e) => return e.to_json(),
                }
            };
            let old_decls =
                declarations(parser, &old_text, old_path.as_deref().unwrap_or(&file.path));
            let new_decls = declarations(parser, &new_text, &file.path);
            let fold_case = parser.language_name() == "bsl";
            let (changed, outside_hunks) = map_changes(
                &file.path,
                old_path.as_deref(),
                &old_decls,
                &new_decls,
                &hunks,
                fold_case,
            );
            functions.extend(changed);
            if outside_hunks > 0 {
                outside.push(json!({"path": file.path, "hunks": outside_hunks}));
            }
        }
    }
    let mut by_change: BTreeMap<&str, usize> = BTreeMap::new();
    for f in &functions {
        *by_change.entry(f.change).or_default() += 1;
    }
    let total = functions.len();
    let offset = params.offset.unwrap_or(0);
    let starts: Vec<(String, String)> = functions
        .iter()
        .filter(|f| f.change != "deleted")
        .map(|f| (f.path.clone(), f.name.clone()))
        .collect();
    let shown: Vec<ChangedFunction> = functions.into_iter().skip(offset).take(limit).collect();
    let files_seen = files_offset.saturating_add(files_examined);
    let files_truncated = files_total > files_seen;
    let mut page = PageInfo::of_total(offset, shown.len(), total);
    let truncated = page.has_more;
    if files_offset > 0 || files_truncated {
        // Счёт процедур относится только к файлам этого вызова.
        page.total = None;
    }
    response["files_total"] = files_total.into();
    response["files_examined"] = files_examined.into();
    response["files_truncated"] = files_truncated.into();
    response["functions_total"] = total.into();
    response["by_change"] = json!(by_change);
    response["shown"] = shown.len().into();
    response["truncated"] = truncated.into();
    response["functions"] = json!(shown);
    response["changes_outside_functions"] = json!(outside);
    response["files_skipped_total"] = skipped.len().into();
    skipped.truncate(EXAMPLES_SHOWN);
    response["files_skipped"] = json!(skipped);
    if files_truncated && !truncated {
        // Процедуры этих файлов кончились, дальше — следующие файлы. Смещение за концом
        // переходит к ним остатком.
        let mut pin = pin;
        pin["files_offset"] = files_seen.into();
        let rest = offset.saturating_sub(total);
        response["page"] = crate::mcp::page::block(offset, shown.len(), None, Some(rest), pin);
    } else {
        if files_offset > 0 && !truncated && offset == 0 {
            response["page"] = crate::mcp::page::block(offset, shown.len(), None, None, json!({}));
        }
        put_page(&mut response, page, pin);
    }
    if files_truncated {
        response["hint"] = format!(
            "разобрано {files_examined} изменённых файлов из {files_total}: functions_total и by_change \
             относятся только к ним; остальные — по page.next_call, либо сузьте path_glob или диапазон"
        )
        .into();
    } else if truncated {
        response["hint"] =
            "список обрезан по limit: увеличьте limit или сузьте path_glob/диапазон".into();
    } else if let Some(hint) = missed_mask {
        response["hint"] = hint.into();
    }
    if params.include_entry_points.unwrap_or(false) {
        let mut section = entry_points_section(entry, &starts, max_depth, max_nodes).await;
        if files_truncated && section["supported"] == true {
            section["incomplete"] = true.into();
        }
        response["entry_points"] = section;
    }
    ok_json(response)
}

async fn entry_points_section(
    entry: &RepoEntry,
    starts: &[(String, String)],
    max_depth: usize,
    max_nodes: usize,
) -> Value {
    let unsupported =
        |reason: &str| json!({"supported": false, "reason": reason, "note": DYNAMIC_CALLS_NOTE});
    let Some(processor) = entry.processor.as_deref() else {
        return unsupported("обход к точкам входа доступен для репозиториев 1С (BSL)");
    };
    if entry.storage.is_none() {
        return unsupported("индекс репозитория недоступен");
    }
    if let Some(status) = crate::mcp::tools::check_path_status_text(entry).await {
        let mut section = unsupported("индекс ещё не готов");
        section["status"] = serde_json::from_str(&status).unwrap_or(Value::String(status));
        return section;
    }
    let storage = match entry.storage_pool().get().await {
        Ok(storage) => storage,
        Err(e) => return unsupported(&format!("storage pool: {e}")),
    };
    walk_entry_points(&storage, processor, starts, max_depth, max_nodes)
}

fn defined_in(storage: &Storage, path: &str, name: &str) -> bool {
    storage
        .conn()
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM functions f JOIN files fi ON fi.id = f.file_id \
             WHERE fi.path = ?1 AND f.name = ?2)",
            rusqlite::params![path, name],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
}

fn definitions_count(storage: &Storage, name: &str) -> i64 {
    storage
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM functions WHERE name = ?1",
            [name],
            |row| row.get(0),
        )
        .unwrap_or(0)
}

/// Относится ли привязка платформы к процедуре этого модуля.
///
/// У подписки и обработчика по соглашению `path` — модуль с процедурой. У
/// привязки формы `path` — описание формы (`…/Ext/Form.xml` в выгрузке
/// Конфигуратора, `…/Form.form` в EDT), а модуль лежит в том же каталоге.
fn binding_targets(binding: &Value, kind: &str, module_path: &str) -> bool {
    let Some(path) = binding["path"].as_str() else {
        return false;
    };
    if path == module_path {
        return true;
    }
    if kind != "form_binding" {
        return false;
    }
    if let Some(dir) = path.strip_suffix("/Form.xml") {
        return module_path.strip_suffix("/Form/Module.bsl") == Some(dir);
    }
    path.strip_suffix("/Form.form")
        .is_some_and(|dir| module_path.strip_suffix("/Module.bsl") == Some(dir))
}

/// Ограниченный обход вверх от изменённых процедур к точкам входа.
///
/// Узел — пара «путь, имя»: одноимённые процедуры разных модулей не
/// смешиваются, потому что вызывающие берутся только с подтверждённым адресом
/// именно этого определения (`resolved_callers`). Привязка платформы считается
/// подтверждённой, если указывает на тот же файл либо имя в индексе одно.
fn walk_entry_points(
    storage: &Storage,
    processor: &dyn LanguageProcessor,
    starts: &[(String, String)],
    max_depth: usize,
    max_nodes: usize,
) -> Value {
    let mut queue: VecDeque<(String, String, usize, String)> = VecDeque::new();
    let mut visited: HashSet<(String, String, String)> = HashSet::new();
    let mut not_in_index = Vec::new();
    let starts_truncated = starts.len() > WALK_START_CAP;
    let mut nodes_capped = false;
    for (path, name) in starts.iter().take(WALK_START_CAP) {
        if !defined_in(storage, path, name) {
            not_in_index.push(format!("{path}::{name}"));
            continue;
        }
        let origin = format!("{path}::{name}");
        let key = (path.clone(), name.to_lowercase(), origin.clone());
        if visited.contains(&key) {
            continue;
        }
        if visited.len() == max_nodes {
            nodes_capped = true;
            break;
        }
        visited.insert(key);
        queue.push_back((path.clone(), name.clone(), 0, origin));
    }
    let mut entry_points: Vec<Value> = Vec::new();
    let mut seen_entries = HashSet::new();
    let mut unconfirmed = 0usize;
    let mut no_callers: Vec<String> = Vec::new();
    let mut depth_exhausted = false;
    while let Some((path, name, depth, origin)) = queue.pop_front() {
        let mut confirmed_binding = false;
        // По имени показаны не все привязки: своя у одного из тёзок — отдельно.
        let namesakes = storage
            .definition_places(&name, 0)
            .map_or(2, |found| found.0);
        let own = match namesakes {
            0 | 1 => Vec::new(),
            _ => processor.bindings_of_definition(storage, &name, &path),
        };
        let bindings = processor
            .declarative_callers(storage, &name)
            .into_iter()
            .chain(own)
            .chain(processor.indexed_entry_points(storage, &path, &name));
        for binding in bindings {
            let kind = binding["kind"].as_str().unwrap_or_default().to_string();
            // Перехват расширением — связь двух процедур, а не вызов платформы.
            if kind.starts_with("extension_override") {
                continue;
            }
            let confirmed = binding_targets(&binding, &kind, &path)
                || (kind == "subscription"
                    && binding.get("path").is_none()
                    && definitions_count(storage, &name) == 1);
            if !confirmed {
                unconfirmed += 1;
                continue;
            }
            confirmed_binding = true;
            let key = (
                origin.clone(),
                path.clone(),
                name.clone(),
                kind.clone(),
                binding["caller"].to_string(),
            );
            if seen_entries.insert(key) {
                entry_points.push(json!({
                    "changed": origin,
                    "name": name,
                    "path": path,
                    "kind": kind,
                    "binding": binding.get("caller").cloned().unwrap_or(Value::Null),
                    "depth": depth,
                }));
            }
        }
        let callers = match processor.resolved_callers(storage, &name, &|p| p == path) {
            Ok(callers) => callers,
            Err(e) => {
                return json!({
                    "supported": false,
                    "reason": format!("include_entry_points: {e:#}"),
                    "note": DYNAMIC_CALLS_NOTE,
                })
            }
        };
        if callers.is_empty() && !confirmed_binding {
            no_callers.push(format!("{path}::{name}"));
        }
        if callers.is_empty() {
            continue;
        }
        if depth >= max_depth {
            depth_exhausted = true;
            continue;
        }
        for call in callers {
            let caller_path = crate::mcp::tools::lookup_path(storage, call.file_id);
            if caller_path.is_empty() || call.caller.is_empty() {
                continue;
            }
            let key = (
                caller_path.clone(),
                call.caller.to_lowercase(),
                origin.clone(),
            );
            if visited.contains(&key) {
                continue;
            }
            if visited.len() == max_nodes {
                nodes_capped = true;
                break;
            }
            visited.insert(key);
            queue.push_back((caller_path, call.caller, depth + 1, origin.clone()));
        }
    }
    let total = entry_points.len();
    entry_points.truncate(ENTRY_POINTS_SHOWN);
    let no_callers_total = no_callers.len();
    no_callers.truncate(EXAMPLES_SHOWN);
    json!({
        "supported": true,
        "max_depth": max_depth,
        "nodes_visited": visited.len(),
        "max_nodes": max_nodes,
        "nodes_capped": nodes_capped,
        "depth_exhausted": depth_exhausted,
        "starts_total": starts.len(),
        "starts_truncated": starts_truncated,
        "incomplete": nodes_capped || depth_exhausted || unconfirmed > 0 || starts_truncated || !not_in_index.is_empty(),
        "entry_points_total": total,
        "entry_points_truncated": total > ENTRY_POINTS_SHOWN,
        "entry_points": entry_points,
        "unconfirmed_bindings": unconfirmed,
        "no_known_callers_total": no_callers_total,
        "no_known_callers": no_callers,
        "not_in_index": not_in_index,
        "graph": "текущий индекс репозитория",
        "note": DYNAMIC_CALLS_NOTE,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{GitChangedFunctionsParams, RepoGitConfig};
    use std::path::Path;

    fn decl(name: &str, start: usize, end: usize) -> Decl {
        Decl {
            name: name.to_string(),
            qualified_name: None,
            line_start: start,
            line_end: end,
        }
    }

    /// Форма записей `bsl-extension`: у подписки и соглашения `path` — модуль,
    /// у привязки формы — описание формы рядом с модулем.
    #[test]
    fn bindings_point_to_the_module_or_its_form() {
        let module = "Catalogs/A/Forms/F/Ext/Form/Module.bsl";
        let form = json!({"kind": "form_binding", "path": "Catalogs/A/Forms/F/Ext/Form.xml"});
        assert!(binding_targets(&form, "form_binding", module));
        assert!(!binding_targets(
            &form,
            "form_binding",
            "Catalogs/A/Forms/G/Ext/Form/Module.bsl"
        ));
        let edt = json!({"kind": "form_binding", "path": "Catalogs/A/Forms/F/Form.form"});
        assert!(binding_targets(
            &edt,
            "form_binding",
            "Catalogs/A/Forms/F/Module.bsl"
        ));
        let subscription =
            json!({"kind": "subscription", "path": "CommonModules/M/Ext/Module.bsl"});
        assert!(binding_targets(
            &subscription,
            "subscription",
            "CommonModules/M/Ext/Module.bsl"
        ));
        assert!(!binding_targets(
            &subscription,
            "subscription",
            "CommonModules/N/Ext/Module.bsl"
        ));
        // Чужой каталог описания подтверждает только привязку формы.
        let near = json!({"kind": "subscription", "path": "CommonModules/M/Ext/Other.xml"});
        assert!(!binding_targets(
            &near,
            "subscription",
            "CommonModules/M/Ext/Module.bsl"
        ));
        assert!(!binding_targets(
            &json!({"kind": "form_binding_ambiguous"}),
            "form_binding_ambiguous",
            module
        ));
    }

    #[test]
    fn hunk_headers_keep_both_sides() {
        let patch =
            "diff --git a/x b/x\n@@ -3,2 +3 @@ Процедура\n-a\n@@ -10,0 +11,4 @@\n@@ -20 +0,0 @@\n";
        assert_eq!(
            parse_hunks(patch),
            [
                Hunk {
                    old: Some(Span { start: 3, end: 4 }),
                    new: Some(Span { start: 3, end: 3 }),
                },
                Hunk {
                    old: None,
                    new: Some(Span { start: 11, end: 14 }),
                },
                Hunk {
                    old: Some(Span { start: 20, end: 20 }),
                    new: None,
                },
            ]
        );
    }

    #[test]
    fn changes_map_to_both_sides_of_the_diff() {
        let old = [
            decl("Один", 1, 5),
            decl("Удалить", 7, 9),
            decl("Нетронутая", 11, 13),
        ];
        let new = [
            decl("ОДИН", 1, 6),
            decl("Нетронутая", 8, 10),
            decl("Новая", 12, 14),
        ];
        let hunks = [
            // Правка внутри «Один».
            Hunk {
                old: Some(Span { start: 3, end: 3 }),
                new: Some(Span { start: 3, end: 4 }),
            },
            // Удаление «Удалить» целиком.
            Hunk {
                old: Some(Span { start: 6, end: 9 }),
                new: None,
            },
            // Добавление «Новая» и комментарий вне процедур.
            Hunk {
                old: None,
                new: Some(Span { start: 11, end: 14 }),
            },
            Hunk {
                old: None,
                new: Some(Span { start: 11, end: 11 }),
            },
        ];
        let (changed, outside) = map_changes("m.bsl", None, &old, &new, &hunks, true);
        let summary: Vec<_> = changed
            .iter()
            .map(|f| (f.name.as_str(), f.change))
            .collect();
        assert_eq!(
            summary,
            [
                ("ОДИН", "modified"),
                ("Удалить", "deleted"),
                ("Новая", "added")
            ]
        );
        assert_eq!(changed[1].line_start, None);
        assert_eq!(changed[1].old_line_start, Some(7));
        assert_eq!(changed[2].old_line_start, None);
        assert_eq!(outside, 1);
        // Без свёртки регистра (не BSL) смена регистра — удаление и добавление.
        let (strict, _) = map_changes("m.py", None, &old, &new, &hunks, false);
        assert!(strict
            .iter()
            .any(|f| f.name == "Один" && f.change == "deleted"));
        assert!(strict
            .iter()
            .any(|f| f.name == "ОДИН" && f.change == "added"));
    }

    #[test]
    fn module_level_edits_and_renamed_procedures() {
        let old = [decl("Старое", 3, 5)];
        let new = [decl("Новое", 3, 5)];
        let hunk = [Hunk {
            old: Some(Span { start: 3, end: 3 }),
            new: Some(Span { start: 3, end: 3 }),
        }];
        let (changed, outside) = map_changes("n.bsl", Some("o.bsl"), &old, &new, &hunk, true);
        let summary: Vec<_> = changed
            .iter()
            .map(|f| (f.name.as_str(), f.change))
            .collect();
        assert_eq!(summary, [("Новое", "added"), ("Старое", "deleted")]);
        assert!(changed
            .iter()
            .all(|f| f.old_path.as_deref() == Some("o.bsl")));
        assert_eq!(outside, 0);
        let comment = [Hunk {
            old: Some(Span { start: 1, end: 1 }),
            new: Some(Span { start: 1, end: 1 }),
        }];
        let (none, outside) = map_changes("n.bsl", None, &old, &old, &comment, true);
        assert!(none.is_empty());
        assert_eq!(outside, 1);
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = super::super::git_command()
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Тест")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Тест")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git запускается");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn git_available() -> bool {
        super::super::git_command()
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn params(from: Option<&str>, entry_points: bool) -> GitChangedFunctionsParams {
        GitChangedFunctionsParams {
            offset: None,
            files_offset: None,
            repo: "demo".into(),
            from: from.map(str::to_string),
            to: None,
            path_glob: None,
            limit: None,
            include_entry_points: Some(entry_points),
            max_depth: None,
            max_nodes: None,
            tz: None,
        }
    }

    /// Изменённых файлов больше предела разбора: страницы переходят к следующим файлам и
    /// вместе дают все процедуры, при любом размере страницы.
    #[tokio::test]
    async fn pages_go_on_to_the_next_files() {
        if !git_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-b", "main"]);
        write(&dir.join("start.txt"), "x\n");
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-m", "первый"]);
        let files = MAX_FILES * 2 + 3;
        for i in 0..files {
            let text = format!("def a{i:02}():\n    pass\n\n\ndef b{i:02}():\n    pass\n");
            write(&dir.join(format!("m{i:02}.py")), &text);
        }
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-m", "второй"]);
        let entry = RepoEntry {
            root_path: Some(dir.to_path_buf()),
            storage: None,
            ip: "127.0.0.1".into(),
            port: 8011,
            is_local: true,
            language: Some("python".into()),
            processor: None,
            git_config: RepoGitConfig {
                enabled: true,
                git_path: None,
            },
        };
        let all: Vec<String> = (0..files)
            .flat_map(|i| [format!("a{i:02}"), format!("b{i:02}")])
            .collect();
        for (limit, start) in [
            (1000, 0),
            (16, 0),
            (5, 0),
            (5, 7),
            (5, 16),
            (5, 37),
            (5, 500),
        ] {
            let (mut names, mut offset, mut files_offset) = (Vec::new(), start, 0);
            for _ in 0..files * 2 {
                let mut call = params(Some("HEAD~1"), false);
                call.limit = Some(limit);
                call.offset = Some(offset);
                call.files_offset = Some(files_offset);
                call.path_glob = Some(String::new()); // пустая маска - маска не задана
                let reply: Value =
                    serde_json::from_str(&git_changed_functions(&entry, call).await).unwrap();
                let rows = reply["functions"].as_array().unwrap();
                names.extend(rows.iter().map(|f| f["name"].as_str().unwrap().to_string()));
                let page = &reply["page"];
                if page["has_more"] != true {
                    break;
                }
                offset = page["next_offset"].as_u64().unwrap() as usize;
                if let Some(next) = page["pin"]["files_offset"].as_u64() {
                    files_offset = next as usize;
                }
            }
            assert_eq!(
                names,
                all[start.min(all.len())..],
                "limit {limit}, offset {start}"
            );
        }
    }

    #[tokio::test]
    async fn range_reports_procedures_from_both_revisions() {
        if !git_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "core.autocrlf", "false"]);
        let a = "Процедура Один()\n\tА = 1;\nКонецПроцедуры\n\nПроцедура Два()\nКонецПроцедуры\n";
        let b = "Процедура Один()\nКонецПроцедуры\n\nПроцедура Семь()\n\tА = 7;\nКонецПроцедуры\n\n\
                 Процедура Восемь()\n\tА = 8;\nКонецПроцедуры\n\nПроцедура Девять()\n\tА = 9;\nКонецПроцедуры\n";
        write(&dir.join("A/Module.bsl"), a);
        write(&dir.join("B/Module.bsl"), b);
        write(&dir.join("notes.txt"), "x\n");
        write(
            &dir.join("D/Module.bsl"),
            "Процедура Шесть()\nКонецПроцедуры\n",
        );
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-m", "первый"]);
        let a2 = "// шапка\nПроцедура Один()\n\tА = 2;\nКонецПроцедуры\n\nПроцедура Три()\nКонецПроцедуры\n";
        write(&dir.join("A/Module.bsl"), a2);
        // Переименование модуля с небольшой правкой, удаление и добавление.
        write(
            &dir.join("C/Module.bsl"),
            &format!("{b}\nПроцедура Четыре()\nКонецПроцедуры\n"),
        );
        std::fs::remove_file(dir.join("B/Module.bsl")).unwrap();
        std::fs::remove_file(dir.join("D/Module.bsl")).unwrap();
        write(&dir.join("E/Module.bsl"), "Функция Пять()\nКонецФункции\n");
        write(&dir.join("notes.txt"), "y\n");
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-m", "второй"]);

        let entry = RepoEntry {
            root_path: Some(dir.to_path_buf()),
            storage: None,
            ip: "127.0.0.1".into(),
            port: 8011,
            is_local: true,
            language: Some("bsl".into()),
            processor: None,
            git_config: RepoGitConfig {
                enabled: true,
                git_path: None,
            },
        };
        let reply: Value = serde_json::from_str(
            &git_changed_functions(&entry, params(Some("HEAD~1"), true)).await,
        )
        .unwrap();
        let summary: Vec<(String, String, String)> = reply["functions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["path"].as_str().unwrap().into(),
                    f["name"].as_str().unwrap().into(),
                    f["change"].as_str().unwrap().into(),
                )
            })
            .collect();
        let expected: Vec<(String, String, String)> = [
            ("A/Module.bsl", "Один", "modified"),
            ("A/Module.bsl", "Два", "deleted"),
            ("A/Module.bsl", "Три", "added"),
            ("C/Module.bsl", "Четыре", "added"),
            ("D/Module.bsl", "Шесть", "deleted"),
            ("E/Module.bsl", "Пять", "added"),
        ]
        .iter()
        .map(|(p, n, c)| (p.to_string(), n.to_string(), c.to_string()))
        .collect();
        // Одноимённая «Один» переименованного модуля C не задета.
        assert_eq!(summary, expected, "{reply}");
        assert_eq!(reply["functions"][3]["old_path"], "B/Module.bsl", "{reply}");
        assert_eq!(reply["files_truncated"], false);
        assert_eq!(
            reply["changes_outside_functions"][0]["path"],
            "A/Module.bsl"
        );
        assert_eq!(reply["files_skipped"][0]["path"], "notes.txt");
        assert_eq!(reply["entry_points"]["supported"], false);

        let empty: Value =
            serde_json::from_str(&git_changed_functions(&entry, params(None, false)).await)
                .unwrap();
        assert_eq!(empty["empty_range"], true);
        assert_eq!(empty["functions_total"], 0);
        assert!(empty.get("entry_points").is_none());

        let missing: Value = serde_json::from_str(
            &git_changed_functions(&entry, params(Some("нет-такой-ревизии"), false)).await,
        )
        .unwrap();
        assert!(missing.get("error").is_some(), "{missing}");
    }

    struct Graph;

    impl LanguageProcessor for Graph {
        fn name(&self) -> &str {
            "bsl"
        }

        fn declarative_callers(&self, _storage: &Storage, name: &str) -> Vec<Value> {
            match name {
                "ПриОткрытии" => {
                    vec![
                        json!({"kind": "form_binding", "caller": "Форма", "path": "F/Ext/Form.xml"}),
                    ]
                }
                "Общая" => {
                    vec![json!({"kind": "subscription", "caller": "Подписка", "path": "X.xml"})]
                }
                _ => Vec::new(),
            }
        }

        fn bindings_of_definition(&self, _storage: &Storage, name: &str, path: &str) -> Vec<Value> {
            Vec::from_iter((name == "Общая" && path == "H/Module.bsl").then(
                || json!({"kind": "platform_convention", "caller": "Платформа", "path": path}),
            ))
        }

        fn resolved_callers(
            &self,
            storage: &Storage,
            name: &str,
            accept: &dyn Fn(&str) -> bool,
        ) -> anyhow::Result<Vec<crate::storage::models::CallRecord>> {
            let edges: &[(&str, &str, &str)] = &[
                // (вызываемая, файл определения, вызывающая в F/Module.bsl)
                ("Изменённая", "A/Module.bsl", "ПриОткрытии"),
                ("ЕщёОдна", "A/Module.bsl", "ПриОткрытии"),
                ("Изменённая", "B/Module.bsl", "Чужая"),
            ];
            let file_id = storage
                .get_file_id_by_path("F/Ext/Form/Module.bsl")?
                .unwrap_or(0);
            Ok(edges
                .iter()
                .filter(|(callee, path, _)| *callee == name && accept(path))
                .map(|(_, _, caller)| crate::storage::models::CallRecord {
                    id: None,
                    file_id,
                    caller: caller.to_string(),
                    callee: name.to_string(),
                    line: 1,
                })
                .collect())
        }
    }

    #[test]
    fn entry_walk_keeps_homonyms_apart_and_reports_limits() {
        let storage = Storage::open_in_memory().unwrap();
        for (path, names) in [
            ("A/Module.bsl", &["Изменённая", "ЕщёОдна"][..]),
            ("B/Module.bsl", &["Изменённая"][..]),
            ("F/Ext/Form/Module.bsl", &["ПриОткрытии", "Чужая"][..]),
            ("G/Module.bsl", &["Общая"][..]),
            ("H/Module.bsl", &["Общая"][..]),
        ] {
            let file_id = storage
                .upsert_file(&crate::storage::models::FileRecord {
                    id: None,
                    path: path.into(),
                    content_hash: path.into(),
                    language: "bsl".into(),
                    lines_total: 1,
                    indexed_at: "2026-12-01".into(),
                    mtime: None,
                    file_size: Some(1),
                })
                .unwrap();
            let records: Vec<_> = names
                .iter()
                .map(|name| crate::storage::models::FunctionRecord {
                    file_id,
                    name: name.to_string(),
                    line_start: 1,
                    line_end: 2,
                    node_hash: name.to_string(),
                    ..Default::default()
                })
                .collect();
            storage.insert_functions(&records).unwrap();
        }
        let starts = [
            ("A/Module.bsl".to_string(), "Изменённая".to_string()),
            ("G/Module.bsl".to_string(), "Общая".to_string()),
            ("Z/Module.bsl".to_string(), "Удалённая".to_string()),
        ];
        let section = walk_entry_points(&storage, &Graph, &starts, 3, WALK_NODE_CAP);
        assert_eq!(section["entry_points_total"], 1, "{section}");
        let found = &section["entry_points"][0];
        assert_eq!(found["name"], "ПриОткрытии");
        assert_eq!(found["changed"], "A/Module.bsl::Изменённая");
        assert_eq!(found["depth"], 1);
        // «Чужая» вызывает одноимённую процедуру модуля B и в обход не попала.
        assert_eq!(section["nodes_visited"], 3);
        // У «Общая» два определения, привязка указывает на описание подписки.
        assert_eq!(section["unconfirmed_bindings"], 1);
        assert_eq!(section["incomplete"], true);
        assert_eq!(section["not_in_index"][0], "Z/Module.bsl::Удалённая");

        // По имени своя привязка не показана (их больше, чем влезает), по файлу — есть.
        let own = [("H/Module.bsl".to_string(), "Общая".to_string())];
        let own = walk_entry_points(&storage, &Graph, &own, 3, WALK_NODE_CAP);
        assert_eq!(own["entry_points_total"], 1, "{own}");
        assert_eq!(own["entry_points"][0]["binding"], "Платформа");
        assert_eq!(own["no_known_callers_total"], 0);

        let shared = [starts[0].clone(), ("A/Module.bsl".into(), "ЕщёОдна".into())];
        let both = walk_entry_points(&storage, &Graph, &shared, 3, WALK_NODE_CAP);
        assert_eq!(both["entry_points_total"], 2, "{both}");
        assert_eq!(both["entry_points"][1]["changed"], "A/Module.bsl::ЕщёОдна");

        let shallow = walk_entry_points(&storage, &Graph, &starts[..1], 0, WALK_NODE_CAP);
        assert_eq!(shallow["depth_exhausted"], true);
        assert_eq!(shallow["entry_points_total"], 0);
    }
}
