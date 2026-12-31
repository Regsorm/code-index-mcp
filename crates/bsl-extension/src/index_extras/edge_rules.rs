//! Правила адресации и отсева рёбер `direct` графа вызовов.
//!
//! Правила считаются в памяти и на всех ядрах, а в базу уходит готовое. Прежде
//! каждое правило было отдельным `UPDATE` по миллиону с лишним рёбер, и весь
//! этап занимал одно ядро. Реализация одна на полный пересбор и на точечное
//! обновление: различается только объём справочников ([`EdgeScope`]), поэтому
//! граф после правок не расходится с построенным с нуля.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use code_index_core::indexer::form_bin::is_bsl_module;
use code_index_core::parser::bsl::RESULT_CALL_PREFIX;
use rayon::prelude::*;
use rusqlite::params;
use unicode_normalization::UnicodeNormalization;

use super::*;

/// Что стало с ребром после правил.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Fate {
    /// Остаётся в слое `direct`, с адресом или без.
    Direct,
    /// Вызов глобальной функции платформы.
    Platform,
    /// Балласт, в граф не попадает.
    Dropped,
}

/// Ребро слоя `direct`: процедура `caller` модуля `path` зовёт `callee`.
pub(crate) struct Edge {
    /// Строка `proc_call_graph`; у полного пересбора её ещё нет (`0`).
    id: i64,
    pub(crate) path: Arc<str>,
    pub(crate) caller: Box<str>,
    pub(crate) callee: Box<str>,
    /// Адрес цели, `<путь>::<имя>`.
    pub(crate) key: Option<Box<str>>,
    pub(crate) fate: Fate,
}

impl Edge {
    fn new(id: i64, path: Arc<str>, caller: &str, callee: &str) -> Self {
        Edge {
            id,
            path,
            caller: caller.into(),
            callee: callee.into(),
            key: None,
            fate: Fate::Direct,
        }
    }

    /// Строка того же вызывающего с готовым адресом: вызов с несколькими адресами.
    pub(crate) fn addressed(&self, callee: &str, key: &str) -> Self {
        let mut edge = Edge::new(0, self.path.clone(), &self.caller, callee);
        edge.key = Some(key.into());
        edge
    }

    /// Адреса ещё нет, и ребро не отнесено к платформе или балласту.
    pub(crate) fn open(&self) -> bool {
        self.key.is_none() && self.fate == Fate::Direct
    }

    pub(crate) fn caller_key(&self) -> String {
        format!("{}::{}", self.path, self.caller)
    }

    /// `Приёмник.Метод` с одной точкой, без пометки «вызов от результата».
    fn receiver_call(&self) -> Option<(&str, &str)> {
        self.callee
            .split_once('.')
            .filter(|(_, m)| !m.contains('.') && !self.callee.starts_with(RESULT_CALL_PREFIX))
    }
}

/// Перечень имён платформы или общих модулей. В модулях BSL регистр имени не важен;
/// у кода на других языках в той же базе `add` и `Add` — разные имена.
#[derive(Default)]
struct NameSet {
    exact: HashSet<String>,
    folded: HashSet<String>,
}

impl NameSet {
    fn of(names: &[&str]) -> Self {
        let mut set = Self::default();
        names.iter().for_each(|name| set.insert(name));
        set
    }

    fn insert(&mut self, name: &str) {
        self.folded.insert(name.to_lowercase());
        self.exact.insert(name.to_owned());
    }

    /// Есть ли в перечне `name` из вызова `e`.
    fn has(&self, e: &Edge, name: &str) -> bool {
        if is_bsl_module(std::path::Path::new(&*e.path)) {
            self.folded.contains(&name.to_lowercase())
        } else {
            self.exact.contains(name)
        }
    }
}

/// Приёмник — `ЭтотОбъект` или `ЭтаФорма`.
fn is_this(receiver: &str) -> bool {
    is_this_object(receiver) || is_this_form(receiver)
}

fn is_this_object(receiver: &str) -> bool {
    matches!(
        receiver.to_lowercase().as_str(),
        "этотобъект" | "thisobject"
    )
}

fn is_this_form(receiver: &str) -> bool {
    matches!(receiver.to_lowercase().as_str(), "этаформа" | "thisform")
}

/// Модуль формы, в том числе внешней обработки.
pub(crate) fn is_any_form(path: &str) -> bool {
    crate::form_bindings::is_form_module_path(path) || path.ends_with("/Form.obj.bsl")
}

/// Обычная ли это форма. У внешней обработки оба вида лежат в `Form.obj.bsl`, вид
/// назван в `Form.json`. Нет описания — управляемую выдают директивы компиляции.
pub(crate) fn is_ordinary_form(conn: &rusqlite::Connection, path: &str) -> Result<bool> {
    if path.ends_with("/Form.bin") {
        return Ok(true);
    }
    if !path.ends_with("/Form.obj.bsl") {
        return Ok(false);
    }
    if let Some(ordinary) = is_ordinary_by_description(conn, path)? {
        return Ok(ordinary);
    }
    let managed = conn
        .prepare_cached(
            "SELECT 1 FROM files f JOIN functions p ON p.file_id = f.id \
             WHERE f.path = ?1 AND p.docstring GLOB '*&[НнAa]*' LIMIT 1",
        )?
        .exists([path])?;
    Ok(!managed)
}

/// Порядок `(caller_proc_key, callee_proc_name)` — тот же, что у текста
/// `<путь>::<процедура>`: в нём строки ложатся в ключ уникальности графа.
fn graph_order(a: &Edge, b: &Edge) -> std::cmp::Ordering {
    let callers = if a.path == b.path {
        a.caller.cmp(&b.caller)
    } else {
        // Общая длина путей — одним сравнением памяти, остаток — побайтно.
        let common = a.path.len().min(b.path.len());
        let rest = |e: &Edge| {
            let mut key = e.path.as_bytes()[common..].to_vec();
            key.extend_from_slice(b"::");
            key.extend_from_slice(e.caller.as_bytes());
            key
        };
        a.path.as_bytes()[..common]
            .cmp(&b.path.as_bytes()[..common])
            .then_with(|| rest(a).cmp(&rest(b)))
    };
    callers.then_with(|| a.callee.cmp(&b.callee))
}

/// Все вызовы репозитория без повторов, в порядке [`graph_order`].
pub(crate) fn load_all_edges(conn: &rusqlite::Connection) -> Result<Vec<Edge>> {
    let paths = file_paths(conn)?;
    let mut edges: Vec<Edge> = Vec::new();
    // Повторы убираются по мере чтения: строки одного файла идут подряд, и в
    // памяти не лежат все вызовы сразу. Разорванный файл доберёт общий проход.
    let mut start = 0usize;
    let mut current = None;
    let mut stmt = conn.prepare(
        "SELECT file_id, caller, callee FROM calls \
         WHERE caller IS NOT NULL AND callee IS NOT NULL",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let file: i64 = row.get(0)?;
        if current != Some(file) {
            dedup_tail(&mut edges, start);
            start = edges.len();
            current = Some(file);
        }
        if let Some(path) = paths.get(&file) {
            edges.push(Edge::new(
                0,
                path.clone(),
                row.get_ref(1)?.as_str()?,
                row.get_ref(2)?.as_str()?,
            ));
        }
    }
    dedup_tail(&mut edges, start);
    edges.par_sort_unstable_by(graph_order);
    edges.dedup_by(|a, b| graph_order(a, b).is_eq());
    Ok(edges)
}

fn dedup_tail(edges: &mut Vec<Edge>, start: usize) {
    let mut tail = edges.split_off(start);
    tail.sort_unstable_by(graph_order);
    tail.dedup_by(|a, b| graph_order(a, b).is_eq());
    edges.append(&mut tail);
}

fn file_paths(conn: &rusqlite::Connection) -> Result<HashMap<i64, Arc<str>>> {
    let mut stmt = conn.prepare("SELECT id, path FROM files")?;
    let mut rows = stmt.query([])?;
    let mut paths = HashMap::new();
    while let Some(row) = rows.next()? {
        paths.insert(row.get(0)?, Arc::from(row.get_ref(1)?.as_str()?));
    }
    Ok(paths)
}

/// Записать источники рёбер (`direct_edge_files`). Порядок вставки задан ключом
/// уникальности таблицы: строки ложатся в его дерево по возрастанию.
pub(crate) fn store_edge_sources(conn: &rusqlite::Connection, edges: &[Edge]) -> Result<usize> {
    let mut order: Vec<&Edge> = edges.iter().collect();
    order.par_sort_unstable_by(|a, b| {
        (&a.caller, &a.callee, &a.path).cmp(&(&b.caller, &b.callee, &b.path))
    });
    let mut insert = conn.prepare(
        "INSERT OR IGNORE INTO direct_edge_files (repo, caller, callee, source_file) \
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    let mut count = 0;
    for e in order {
        count += insert.execute(params![REPO_DEFAULT, &*e.caller, &*e.callee, &*e.path])?;
    }
    Ok(count)
}

const INSERT_EDGE: &str = "INSERT OR IGNORE INTO proc_call_graph \
     (repo, caller_proc_key, callee_proc_name, callee_proc_key, call_type) \
     VALUES (?1, ?2, ?3, ?4, ?5)";

/// Записать выжившие рёбра полного пересбора в граф.
pub(crate) fn store_all_edges(conn: &rusqlite::Connection, edges: &[Edge]) -> Result<usize> {
    let mut insert = conn.prepare(INSERT_EDGE)?;
    let mut count = 0;
    for e in edges {
        let call_type = match e.fate {
            Fate::Direct => "direct",
            Fate::Platform => "platform",
            Fate::Dropped => continue,
        };
        count += insert.execute(params![
            REPO_DEFAULT,
            e.caller_key(),
            &*e.callee,
            e.key.as_deref(),
            call_type
        ])?;
    }
    Ok(count)
}

/// Точечное обновление: рёбра области пакета (`tmp_pcg_keys`) без адреса
/// проходят те же правила, что при полном пересборе, и правятся в графе на
/// месте. Транзакцией управляет вызывающий.
pub(crate) fn resolve_and_prune_batch_edges(conn: &rusqlite::Connection) -> Result<()> {
    let mut edges = load_batch_edges(conn)?;
    if edges.is_empty() {
        return Ok(());
    }
    resolve_and_prune_edges(conn, EdgeScope::Batch, &mut edges)?;
    store_batch_edges(conn, &edges)
}

fn load_batch_edges(conn: &rusqlite::Connection) -> Result<Vec<Edge>> {
    let mut stmt = conn.prepare(
        "SELECT id, caller_proc_key, callee_proc_name FROM proc_call_graph \
         WHERE repo = ?1 AND call_type = 'direct' AND callee_proc_key IS NULL \
           AND caller_proc_key IN (SELECT key FROM tmp_pcg_keys)",
    )?;
    let mut rows = stmt.query([REPO_DEFAULT])?;
    let mut edges = Vec::new();
    let mut last: Arc<str> = Arc::from("");
    while let Some(row) = rows.next()? {
        let key = row.get_ref(1)?.as_str()?;
        let (path, caller) = key.split_once("::").unwrap_or(("", key));
        if *last != *path {
            last = Arc::from(path);
        }
        let callee = row.get_ref(2)?.as_str()?;
        edges.push(Edge::new(row.get(0)?, last.clone(), caller, callee));
    }
    Ok(edges)
}

fn store_batch_edges(conn: &rusqlite::Connection, edges: &[Edge]) -> Result<()> {
    let mut address =
        conn.prepare("UPDATE proc_call_graph SET callee_proc_key = ?2 WHERE id = ?1")?;
    let mut platform =
        conn.prepare("UPDATE proc_call_graph SET call_type = 'platform' WHERE id = ?1")?;
    let mut drop_row = conn.prepare("DELETE FROM proc_call_graph WHERE id = ?1")?;
    // Строки вызовов с несколькими адресами в графе ещё не лежат.
    let (old, added): (Vec<&Edge>, Vec<&Edge>) = edges.iter().partition(|e| e.id != 0);
    let mut insert = conn.prepare(INSERT_EDGE)?;
    for e in added {
        insert.execute(params![
            REPO_DEFAULT,
            e.caller_key(),
            &*e.callee,
            e.key.as_deref(),
            "direct"
        ])?;
    }
    for e in old {
        match (e.fate, &e.key) {
            (Fate::Direct, Some(key)) => address.execute(params![e.id, &**key])?,
            (Fate::Direct, None) => 0,
            (Fate::Platform, _) => platform.execute([e.id])?,
            (Fate::Dropped, _) => drop_row.execute([e.id])?,
        };
    }
    Ok(())
}

/// Справочники правил. При полном пересборе — по всей конфигурации, при точечном
/// обновлении — только то, что могут спросить рёбра пакета.
struct Lookups {
    /// Модуль → имя процедуры в нижнем регистре → имя, как объявлено.
    local: HashMap<Arc<str>, HashMap<String, Box<str>>>,
    /// Модуль расширения → тот же модуль основной конфигурации.
    base: HashMap<String, String>,
    /// Экспортное имя в нижнем регистре → адрес; `None` — экспортов несколько.
    unique: HashMap<String, Option<Box<str>>>,
    /// `<общий модуль>.<метод>` в нижнем регистре → адрес; `None` — их несколько.
    common: HashMap<String, Option<Box<str>>>,
    /// `<папка>.<объект>.<метод>` в нижнем регистре → адрес в модуле менеджера.
    manager: HashMap<String, Box<str>>,
    /// Экспортные процедуры: `<путь>::<имя в нижнем регистре>` → адрес.
    exported: HashMap<String, Box<str>>,
    /// Имена общих модулей из путей, в том числе без экспортных процедур.
    common_modules: NameSet,
    /// Имя общего модуля → где оно занято: `<путь>::<процедура>` — параметром,
    /// `<путь>::` — переменной модуля. Всё в нижнем регистре.
    shadowed: HashMap<String, HashSet<String>>,
    /// Обычные формы среди вызывающих ([`is_ordinary_form`]).
    ordinary_forms: HashSet<Arc<str>>,
    /// Неглобальные общие модули ([`closed_modules`]).
    closed: HashSet<String>,
    /// Все процедуры `(модуль, имя)`; при точечном обновлении пуст.
    functions: Vec<(Arc<str>, Box<str>)>,
}

impl Lookups {
    fn load(conn: &rusqlite::Connection, scope: EdgeScope, edges: &[Edge]) -> Result<Self> {
        let base = base_modules(conn, scope)?;
        let functions = match scope {
            EdgeScope::All => all_functions(conn)?,
            EdgeScope::Batch => functions_of(
                conn,
                edges
                    .iter()
                    .map(|e| &*e.path)
                    .chain(base.values().map(String::as_str))
                    .collect(),
            )?,
        };
        let mut local: HashMap<Arc<str>, HashMap<String, Box<str>>> = HashMap::new();
        for (path, name) in &functions {
            // Из написаний, различающихся регистром, берётся наименьшее.
            local
                .entry(path.clone())
                .or_default()
                .entry(name.to_lowercase())
                .and_modify(|known| {
                    if **name < **known {
                        *known = name.clone();
                    }
                })
                .or_insert_with(|| name.clone());
        }
        let mut this = Lookups {
            local,
            base,
            unique: HashMap::new(),
            common: HashMap::new(),
            manager: HashMap::new(),
            exported: HashMap::new(),
            common_modules: common_modules(conn)?,
            shadowed: HashMap::new(),
            ordinary_forms: ordinary_forms(conn, edges)?,
            closed: closed_modules(conn)?,
            functions: match scope {
                EdgeScope::All => functions,
                EdgeScope::Batch => Vec::new(),
            },
        };
        this.load_exports(conn, scope, edges)?;
        this.shadowed = shadowed_modules(conn, scope, edges, &this.common_modules)?;
        Ok(this)
    }

    /// Адрес `key` годится для голого вызова из модуля `caller`.
    fn reachable(&self, caller: &str, key: &str) -> bool {
        key.rsplit_once("::")
            .is_some_and(|(target, _)| reachable_by_name(&self.closed, caller, target))
    }

    /// Указывает ли приёмник вызова на сам модуль `path`.
    ///
    /// `ЭтаФорма` вне модуля формы — обычное имя параметра. В обычной форме
    /// `ЭтотОбъект` — объект, а не форма: такой вызов остаётся правилу (д).
    fn is_own_module(&self, path: &str, receiver: &str) -> bool {
        if is_this_form(receiver) {
            return is_any_form(path);
        }
        is_this_object(receiver) && !self.ordinary_forms.contains(path)
    }

    /// Занято ли имя общего модуля `receiver` в процедуре вызова: тогда
    /// `Имя.Метод` — вызов метода параметра или переменной, а не модуля.
    fn is_shadowed(&self, e: &Edge, receiver: &str) -> bool {
        let Some(places) = self.shadowed.get(&receiver.to_lowercase()) else {
            return false;
        };
        let path = e.path.to_lowercase();
        places.contains(&format!("{path}::"))
            || places.contains(&format!("{path}::{}", e.caller.to_lowercase()))
    }

    /// Справочник экспортных процедур. При точечном обновлении — только имена
    /// методов, которые зовёт пакет, во всех написаниях.
    fn load_exports(
        &mut self,
        conn: &rusqlite::Connection,
        scope: EdgeScope,
        edges: &[Edge],
    ) -> Result<()> {
        const COLUMNS: &str = "SELECT name, path, kind, owner, folder FROM exported_procs";
        if scope == EdgeScope::All {
            let mut stmt = conn.prepare(&format!("{COLUMNS} WHERE repo = ?1"))?;
            let mut rows = stmt.query([REPO_DEFAULT])?;
            while let Some(row) = rows.next()? {
                self.add_export(row)?;
            }
            return Ok(());
        }
        let mut stmt = conn.prepare(&format!("{COLUMNS} WHERE repo = ?1 AND name = ?2"))?;
        let mut seen = HashSet::new();
        for e in edges {
            let method = e.callee.rsplit('.').next().unwrap_or_default();
            let method = method.to_lowercase();
            if seen.contains(&method) {
                continue;
            }
            for spelling in code_index_core::storage::bsl_spellings(conn, "export", &method)? {
                let mut rows = stmt.query(params![REPO_DEFAULT, spelling])?;
                while let Some(row) = rows.next()? {
                    self.add_export(row)?;
                }
            }
            seen.insert(method);
        }
        Ok(())
    }

    fn add_export(&mut self, row: &rusqlite::Row<'_>) -> Result<()> {
        let name = row.get_ref(0)?.as_str()?;
        let path = row.get_ref(1)?.as_str()?;
        let kind = row.get_ref(2)?.as_str()?;
        let owner: Option<String> = row.get(3)?;
        let folder: Option<String> = row.get(4)?;
        let key: Box<str> = format!("{path}::{name}").into();
        let folded = name.to_lowercase();
        match (kind, owner, folder) {
            ("common", Some(owner), _) => {
                self.common
                    .entry(format!("{}.{folded}", owner.to_lowercase()))
                    .and_modify(|target| *target = None)
                    .or_insert_with(|| Some(key.clone()));
            }
            ("manager", Some(owner), Some(folder)) => {
                self.manager
                    .entry(format!("{folder}.{owner}.{name}").to_lowercase())
                    .and_modify(|target| {
                        if key < *target {
                            *target = key.clone();
                        }
                    })
                    .or_insert_with(|| key.clone());
            }
            _ => {}
        }
        self.exported
            .entry(format!("{path}::{folded}"))
            .and_modify(|target| {
                if key < *target {
                    *target = key.clone();
                }
            })
            .or_insert_with(|| key.clone());
        self.unique
            .entry(folded)
            .and_modify(|target| *target = None)
            .or_insert(Some(key));
        Ok(())
    }

    /// Процедура `folded` (в нижнем регистре) модуля `path`.
    fn procedure(&self, path: &str, folded: &str) -> Option<Box<str>> {
        let name = self.local.get(path)?.get(folded)?;
        Some(format!("{path}::{name}").into())
    }

    /// Адрес по точным правилам; всё, что не выводится однозначно, остаётся без
    /// адреса — ложная привязка хуже пустой.
    ///
    ///   (а) локальный вызов: голое имя объявлено в модуле вызывателя;
    ///   (а2) вызыватель лежит в расширении, а процедура объявлена в том же
    ///        модуле основной конфигурации, в том числе не экспортная;
    ///   (б) имя принадлежит ровно одной экспортной процедуре конфигурации, и её
    ///        можно вызвать без имени модуля ([`reachable_by_name`]);
    ///   (в) `Модуль.Метод` — экспортный метод общего модуля; `ЭтотОбъект.Метод` и
    ///        `ЭтаФорма.Метод` — экспортный метод своего модуля или модуля основы;
    ///   (г) `Коллекция.Объект.Метод` — экспортный метод модуля менеджера.
    ///        Платформенные методы менеджера (`ПустаяСсылка`) не экспортны.
    fn address(
        &self,
        e: &Edge,
        collections: &HashMap<String, Vec<&'static str>>,
    ) -> Option<Box<str>> {
        let mut segments = e.callee.split('.');
        let first = segments.next()?;
        let Some(second) = segments.next() else {
            let folded = first.to_lowercase();
            return self
                .procedure(&e.path, &folded)
                .or_else(|| self.procedure(self.base.get(&*e.path)?, &folded))
                .or_else(|| {
                    let key = self.unique.get(&folded)?.as_ref()?;
                    self.reachable(&e.path, key).then(|| key.clone())
                });
        };
        let Some(third) = segments.next() else {
            if self.is_shadowed(e, first) {
                return None;
            }
            if self.is_own_module(&e.path, first) {
                let method = second.to_lowercase();
                let own = |path: &str| self.exported.get(&format!("{path}::{method}")).cloned();
                return own(&e.path).or_else(|| own(self.base.get(&*e.path)?));
            }
            return self.common.get(&e.callee.to_lowercase()).cloned().flatten();
        };
        if segments.next().is_some() {
            return None;
        }
        collections
            .get(&first.to_lowercase())?
            .iter()
            .filter_map(|folder| {
                let method = format!("{folder}.{second}.{third}").to_lowercase();
                self.manager.get(&method)
            })
            .min()
            .cloned()
    }
}

/// Обычные формы, из которых зовут через `ЭтотОбъект`.
fn ordinary_forms(conn: &rusqlite::Connection, edges: &[Edge]) -> Result<HashSet<Arc<str>>> {
    let paths: HashSet<&Arc<str>> = edges
        .par_iter()
        .filter(|e| e.path.ends_with("/Form.bin") || e.path.ends_with("/Form.obj.bsl"))
        .filter(|e| e.receiver_call().is_some_and(|(r, _)| is_this_object(r)))
        .map(|e| &e.path)
        .collect();
    let mut out = HashSet::new();
    for path in paths {
        if is_ordinary_form(conn, path)? {
            out.insert(path.clone());
        }
    }
    Ok(out)
}

/// Процедуры всего репозитория: `(модуль, имя)`.
fn all_functions(conn: &rusqlite::Connection) -> Result<Vec<(Arc<str>, Box<str>)>> {
    let paths = file_paths(conn)?;
    let mut stmt = conn.prepare("SELECT file_id, name FROM functions WHERE name IS NOT NULL")?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        if let Some(path) = paths.get(&row.get::<_, i64>(0)?) {
            out.push((path.clone(), row.get_ref(1)?.as_str()?.into()));
        }
    }
    Ok(out)
}

/// Имена параметров из `functions.args`: `(Знач Имя, Режим = "а, б") Экспорт`.
/// Имя — последнее слово перед `=`, `,` или скобкой.
pub(crate) fn parameter_names(args: &str) -> impl Iterator<Item = &str> {
    let list = args.rsplit_once(')').map_or(args, |(list, _)| list);
    list.split([',', '(', ')']).filter_map(|part| {
        let name = part.split('=').next().unwrap_or_default();
        name.split_whitespace().last()
    })
}

/// Где имена общих модулей заняты параметрами процедур и переменными модулей
/// ([`Lookups::shadowed`]). При точечном обновлении — только по модулям пакета.
fn shadowed_modules(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    edges: &[Edge],
    modules: &NameSet,
) -> Result<HashMap<String, HashSet<String>>> {
    let mut out: HashMap<String, HashSet<String>> = HashMap::new();
    let taken = |name: &str| modules.folded.contains(name) || is_this(name);
    let mut parameters = |path: &str, caller: &str, args: &str| {
        for name in parameter_names(args) {
            let name = name.to_lowercase();
            if taken(&name) {
                let place = format!("{path}::{caller}").to_lowercase();
                out.entry(name).or_default().insert(place);
            }
        }
    };
    const ARGS: &str = "SELECT f.path, p.name, p.args FROM files f \
                        CROSS JOIN functions p ON p.file_id = f.id \
                        WHERE length(p.args) > 2";
    const VARIABLES: &str = "SELECT f.path, v.name FROM files f \
                             CROSS JOIN variables v ON v.file_id = f.id \
                             WHERE f.language = 'bsl'";
    let paths: HashSet<&str> = match scope {
        EdgeScope::All => HashSet::new(),
        EdgeScope::Batch => edges.iter().map(|e| &*e.path).collect(),
    };
    let selections: Vec<(String, Vec<&str>)> = match scope {
        EdgeScope::All => vec![(String::new(), Vec::new())],
        EdgeScope::Batch => paths
            .into_iter()
            .map(|path| (" AND f.path = ?1".to_string(), vec![path]))
            .collect(),
    };
    for (filter, bound) in &selections {
        let mut stmt = conn.prepare_cached(&format!("{ARGS} AND f.language = 'bsl'{filter}"))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(bound))?;
        while let Some(row) = rows.next()? {
            let (path, name) = (row.get_ref(0)?.as_str()?, row.get_ref(1)?.as_str()?);
            parameters(path, name, row.get_ref(2)?.as_str()?);
        }
    }
    for (filter, bound) in &selections {
        let mut stmt = conn.prepare_cached(&format!("{VARIABLES}{filter}"))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(bound))?;
        while let Some(row) = rows.next()? {
            let name = row.get_ref(1)?.as_str()?.to_lowercase();
            if taken(&name) {
                let path = row.get_ref(0)?.as_str()?.to_lowercase();
                out.entry(name).or_default().insert(format!("{path}::"));
            }
        }
    }
    Ok(out)
}

/// Процедуры названных модулей.
fn functions_of(
    conn: &rusqlite::Connection,
    paths: HashSet<&str>,
) -> Result<Vec<(Arc<str>, Box<str>)>> {
    let mut stmt = conn.prepare(
        "SELECT p.name FROM files f JOIN functions p ON p.file_id = f.id \
         WHERE f.path = ?1 AND p.name IS NOT NULL",
    )?;
    let mut out = Vec::new();
    for path in paths {
        let shared: Arc<str> = Arc::from(path);
        let mut rows = stmt.query([path])?;
        while let Some(row) = rows.next()? {
            out.push((shared.clone(), row.get_ref(0)?.as_str()?.into()));
        }
    }
    Ok(out)
}

/// Модуль расширения → тот же модуль основной конфигурации, для правила (а2).
/// На точечном проходе — только модули области.
fn base_modules(conn: &rusqlite::Connection, scope: EdgeScope) -> Result<HashMap<String, String>> {
    let mut sql = "SELECT code_path FROM metadata_modules \
                   WHERE repo = ?1 AND extension_name > '' AND code_path IS NOT NULL"
        .to_string();
    if scope == EdgeScope::Batch {
        sql.push_str(" AND code_path IN (SELECT path FROM tmp_pcg_scope)");
    }
    let modules = conn
        .prepare(&sql)?
        .query_map([REPO_DEFAULT], |r| r.get(0))?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    let mut base = HashMap::new();
    for path in modules {
        if let Some(origin) = crate::declarative_bindings::base_module_path(conn, &path)? {
            base.insert(path, origin);
        }
    }
    Ok(base)
}

fn common_modules(conn: &rusqlite::Connection) -> Result<NameSet> {
    let mut stmt =
        conn.prepare("SELECT path FROM files WHERE path LIKE '%CommonModules/%/Module.bsl'")?;
    let mut rows = stmt.query([])?;
    let mut names = NameSet::default();
    while let Some(row) = rows.next()? {
        if let Some(name) = common_module_name(row.get_ref(0)?.as_str()?) {
            names.insert(&name.nfc().collect::<String>());
        }
    }
    Ok(names)
}

/// Все правила по порядку. Трогает только рёбра без адреса.
pub(crate) fn resolve_and_prune_edges(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    edges: &mut Vec<Edge>,
) -> Result<()> {
    // Времена шагов — на уровне отладки: по общей строке «граф вызовов» не
    // видно, какой именно шаг сколько занял.
    let mut t = std::time::Instant::now();
    let mut step = |name: &str| {
        tracing::debug!("резолв: {} — {} мс", name, t.elapsed().as_millis());
        t = std::time::Instant::now();
    };
    let lookups = Lookups::load(conn, scope, edges)?;
    step("справочники");
    apply_exact_rules(&lookups, edges);
    step("точные адреса");
    // Переменная с общим модулем или модулем менеджера — до правила (д): иначе вызов через неё из
    // модуля формы привязался бы к одноимённому методу модуля объекта.
    resolve_callee_keys_by_module_variable(conn, scope, edges)?;
    step("вызовы модулей через фабрику");
    resolve_by_form_owner(conn, scope, &lookups, edges)?;
    step("вызовы из форм в модуль своего объекта");
    // Код на других языках — последним из правил резолва: только то, что не взяли
    // точные правила, и только при единственном кандидате.
    resolve_by_unique_definition(conn, scope, &lookups, edges)?;
    step("вызовы на других языках");
    // Классификация — ПОСЛЕ резолва (адресуемые рёбра уже адресованы) и ДО
    // отсева: отсев ищет балласт среди direct-рёбер, и платформенные вызовы
    // ему не принадлежат — их место в графе сохраняется, меняется только класс.
    classify_platform_calls(conn, scope, &lookups, edges)?;
    step("классификация платформенных вызовов");
    prune_unresolved(conn, &lookups, edges)?;
    step("отсев");
    Ok(())
}

fn apply_exact_rules(lookups: &Lookups, edges: &mut [Edge]) {
    let mut collections: HashMap<String, Vec<&'static str>> = HashMap::new();
    for (form, folder) in crate::code_usages::collection_folder_pairs() {
        let folders = collections.entry(form.to_lowercase()).or_default();
        folders.push(folder);
    }
    edges.par_iter_mut().filter(|e| e.open()).for_each(|e| {
        e.key = lookups.address(e, &collections);
    });
}

/// Только точные правила по рёбрам `proc_call_graph` — для теста, который
/// сверяет область пакета со всем графом.
#[cfg(test)]
pub(crate) fn resolve_exact_in_graph(conn: &rusqlite::Connection, scope: EdgeScope) -> Result<()> {
    if scope == EdgeScope::All {
        conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS tmp_pcg_keys(key TEXT PRIMARY KEY);
             INSERT OR IGNORE INTO tmp_pcg_keys SELECT caller_proc_key FROM proc_call_graph;",
        )?;
    }
    let mut edges = load_batch_edges(conn)?;
    let lookups = Lookups::load(conn, scope, &edges)?;
    apply_exact_rules(&lookups, &mut edges);
    store_batch_edges(conn, &edges)
}

/// Кандидаты в модуль объекта, которому принадлежит модуль формы `path`.
/// Пустой вектор — `path` не модуль формы объекта.
///
/// Раскладка Конфигуратора — `<X>/Forms/<Форма>/Ext/Form/Module.bsl` → модуль
/// объекта `<X>/Ext/ObjectModule.bsl`; 1C:EDT — `<X>/Forms/<Форма>/Module.bsl`
/// → `<X>/ObjectModule.bsl`; внешняя обработка/отчёт —
/// `<X>/Form/<Форма>/Form.obj.bsl` → `<X>/ExternalDataProcessor.obj.bsl`, затем
/// `<X>/ExternalReport.obj.bsl`. Имя формы — ровно один сегмент без `/`.
/// Раскладка Конфигуратора проверяется раньше EDT: её хвост тоже оканчивается
/// на `/Module.bsl`, но у EDT между `/Forms/<Форма>/` и `Module.bsl` ничего нет.
/// Всё прочее (в том числе `.../CommonForms/<Ф>/Ext/Form/Module.bsl` — там нет
/// сегмента `/Forms/`) → пустой вектор.
pub(crate) fn form_owner_object_module_candidates(path: &str) -> Vec<String> {
    let parts: Vec<_> = path.split('/').collect();
    if let Some(([head @ .., "Forms", name], edt)) = crate::form_bindings::form_dir(&parts) {
        if !head.is_empty() && !name.is_empty() {
            let suffix = if edt {
                "ObjectModule.bsl"
            } else {
                "Ext/ObjectModule.bsl"
            };
            return vec![format!("{}/{suffix}", head.join("/"))];
        }
    }
    if let [head @ .., "Form", name, "Form.obj.bsl"] = parts.as_slice() {
        if !head.is_empty() && !name.is_empty() {
            let dir = head.join("/");
            return vec![
                format!("{dir}/ExternalDataProcessor.obj.bsl"),
                format!("{dir}/ExternalReport.obj.bsl"),
            ];
        }
    }
    Vec::new()
}

/// Правило (д): вызов из модуля формы → модуль объекта этой формы.
///
/// В 1С из формы нельзя вызвать процедуру модуля объекта иначе как через
/// переменную с объектом (`РеквизитФормыВЗначение("Объект")`, `ЭтотОбъект()`),
/// поэтому одноточечный вызов из модуля формы, чьё имя метода экспортно в
/// модуле объекта этой формы, привязывается туда. Замер на типовой торговой
/// конфигурации: 501 такой вызов, 91 % подтверждён по присваиванию переменной.
/// Не привязываются: вызовы из процедур с директивой `&НаКлиенте` (`&AtClient`) и вызовы
/// через переменную `Модуль<Имя>` (`Module<Имя>`), если общий модуль `<Имя>` существует. Замер на
/// бухгалтерии (выгрузки EDT и Конфигуратора): из 2830 связей правила оба
/// исключения убирают 60 ложных, верных — ни одной.
/// Правило идёт после (в), (г) и (е), до отсева.
fn resolve_by_form_owner(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    lookups: &Lookups,
    edges: &mut [Edge],
) -> Result<()> {
    let paths: HashSet<Arc<str>> = edges
        .iter()
        .filter(|e| e.open() && e.receiver_call().is_some())
        .map(|e| e.path.clone())
        .collect();
    // Модуль объекта считается существующим, если в нём есть экспортная процедура.
    let with_exports: HashSet<&str> = match scope {
        EdgeScope::All => lookups
            .exported
            .keys()
            .filter_map(|key| key.split_once("::").map(|(path, _)| path))
            .collect(),
        EdgeScope::Batch => HashSet::new(),
    };
    let mut known =
        conn.prepare("SELECT EXISTS (SELECT 1 FROM exported_procs WHERE repo = ?1 AND path = ?2)")?;
    // Клиентские процедуры форм. Из процедуры `&НаКлиенте` модуль объекта
    // недоступен — в переменной там клиентская форма или общий модуль, привязывать
    // такой вызов к модулю объекта нельзя. Директиву разборщик кладёт в
    // `functions.docstring` («procedure &НаКлиенте export», в английском варианте —
    // «procedure &AtClient»); пробелы вокруг образца
    // отсекают `&НаКлиентеНаСервереБезКонтекста`.
    let mut client_of = conn.prepare(
        "SELECT fn.name FROM files f JOIN functions fn ON fn.file_id = f.id \
         WHERE f.path = ?1 \
           AND (lower(' ' || IFNULL(fn.docstring, '') || ' ') LIKE '% &наклиенте %' \
             OR (' ' || IFNULL(fn.docstring, '') || ' ') LIKE '% &AtClient %')",
    )?;
    // Модуль формы → модуль объекта и клиентские процедуры формы.
    let mut forms: HashMap<Arc<str>, (String, HashSet<String>)> = HashMap::new();
    for path in paths {
        for object in form_owner_object_module_candidates(&path) {
            let exists = match scope {
                EdgeScope::All => with_exports.contains(object.as_str()),
                EdgeScope::Batch => known.query_row(params![REPO_DEFAULT, object], |r| r.get(0))?,
            };
            if exists {
                // В обычной форме директива ничего не значит: объект доступен всегда.
                let client = if is_ordinary_form(conn, &path)? {
                    HashSet::new()
                } else {
                    client_of
                        .query_map([&*path], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?
                };
                forms.insert(path, (object, client));
                break;
            }
        }
    }
    if forms.is_empty() {
        return Ok(());
    }
    let modules = &lookups.common_modules.folded;
    let collections = NameSet::of(METADATA_COLLECTIONS);
    edges.par_iter_mut().filter(|e| e.open()).for_each(|e| {
        let Some((object, client)) = forms.get(&e.path) else {
            return;
        };
        let Some((receiver, method)) = e.receiver_call() else {
            return;
        };
        // Квалификатор вызова не должен быть ни именем общего модуля (правило
        // (в)), ни коллекцией метаданных (правило (г)).
        let folded = receiver.to_lowercase();
        let named_module = ["модуль", "module"].iter().any(|prefix| {
            folded
                .strip_prefix(prefix)
                .is_some_and(|m| modules.contains(m))
        });
        // `ЭтотОбъект` и `ЭтаФорма` в форме — сама форма: своего метода в ней не
        // нашлось, и это метод платформы. Обычная форма отличается.
        let this_form = lookups.is_own_module(&e.path, receiver);
        if named_module
            || this_form
            || modules.contains(&folded)
            || collections.folded.contains(&folded)
            || client.contains(&*e.caller)
        {
            return;
        }
        let method = format!("{object}::{}", method.to_lowercase());
        e.key = lookups.exported.get(&method).cloned();
    });
    Ok(())
}

/// Адрес по единственному определению имени без учёта регистра — для кода на
/// других языках. Вызовам из модулей 1С хватает правил (а)–(б): процедура чужого
/// модуля видна им, только если она экспортная.
///
/// Правило «пустой адрес лучше ложного» соблюдается дважды: имя берётся только
/// из числа уже неразрешённых, и адрес ставится, только если нижнему регистру
/// имени соответствует РОВНО одно определение. Два модуля с процедурами,
/// совпадающими с точностью до регистра, — уже неоднозначность, адрес не ставится.
fn resolve_by_unique_definition(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    lookups: &Lookups,
    edges: &mut [Edge],
) -> Result<()> {
    let wanted: HashSet<String> = edges
        .par_iter()
        .filter(|e| e.open() && !is_bsl_module(std::path::Path::new(&*e.path)))
        .map(|e| e.callee.to_lowercase())
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }

    // Адрес по имени в нижнем регистре; `None` — имя неоднозначно.
    let mut map: HashMap<String, Option<Box<str>>> = HashMap::new();
    let mut record = |folded: String, name: &str, path: &str| {
        let key: Box<str> = format!("{path}::{name}").into();
        map.entry(folded)
            .and_modify(|slot| {
                if slot.as_ref() != Some(&key) {
                    *slot = None;
                }
            })
            .or_insert(Some(key));
    };
    if scope == EdgeScope::All {
        for (path, name) in lookups.functions.iter().filter(|(_, n)| !n.is_empty()) {
            let folded = name.to_lowercase();
            if wanted.contains(&folded) {
                record(folded, name, path);
            }
        }
    } else {
        // Один диапазон на возможное написание первой буквы, а путь читаем
        // только для имён из пакета. Сравнение и неоднозначность те же, что
        // у полного прохода.
        let initials: HashSet<_> = wanted.iter().filter_map(|s| s.chars().next()).collect();
        let mut patterns: HashSet<_> = initials
            .into_iter()
            .flat_map(code_index_core::storage::case_insensitive_name_globs)
            .collect();
        if patterns.contains("*") {
            patterns.retain(|p| p == "*");
        }
        let mut names =
            conn.prepare_cached("SELECT DISTINCT name FROM functions WHERE name GLOB ?1")?;
        let mut paths = conn.prepare_cached(
            "SELECT fl.path FROM functions fn JOIN files fl ON fl.id = fn.file_id WHERE fn.name = ?1",
        )?;
        for pattern in patterns {
            let mut candidates = names.query([pattern])?;
            while let Some(row) = candidates.next()? {
                let name = row.get_ref(0)?.as_str()?;
                let folded = name.to_lowercase();
                if wanted.contains(&folded) {
                    let mut paths = paths.query([name])?;
                    while let Some(row) = paths.next()? {
                        record(folded.clone(), name, row.get_ref(0)?.as_str()?);
                    }
                }
            }
        }
    }
    edges.par_iter_mut().filter(|e| e.open()).for_each(|e| {
        if let Some(Some(key)) = map.get(&e.callee.to_lowercase()) {
            if !is_bsl_module(std::path::Path::new(&*e.path)) && lookups.reachable(&e.path, key) {
                e.key = Some(key.clone());
            }
        }
    });
    Ok(())
}

/// Отдельный класс для вызовов глобальных функций платформы.
///
/// Такие рёбра не «неразрешённые»: адреса в конфигурации у них нет по природе.
/// На живой конфигурации это **80 % всех рёбер с пустым адресом** (`Число`,
/// `Дата`, `ПоказатьВопрос`, `НРег`…), поэтому в статистике связывания они
/// искажают картину сильнее всего.
///
/// Отдельный `call_type` нужен не только статистике: канал «прощение по имени»
/// в анализе неиспользуемого кода считает процедуру живой, если её имя совпало с
/// именем неразрешённого ребра. Совпадает оно чаще всего именно с платформенной
/// функцией — то есть сегодня платформенный вызов «спасает» одноимённую
/// процедуру пользователя.
///
/// Безопасность: имя уходит в платформенные ТОЛЬКО если в этой конфигурации у
/// него нет ни одного определения. Иначе пользовательская `Функция Число(...)`
/// потеряла бы входящие вызовы. Определение в модуле BSL считается в любом
/// регистре, на другом языке — только точное.
fn classify_platform_calls(
    conn: &rusqlite::Connection,
    scope: EdgeScope,
    lookups: &Lookups,
    edges: &mut [Edge],
) -> Result<()> {
    let platform: HashSet<String> = crate::platform_globals::platform_globals_lower()
        .into_iter()
        .collect();
    let mut matched: Vec<&mut Edge> = edges
        .par_iter_mut()
        .filter(|e| e.open() && platform.contains(&e.callee.to_lowercase()))
        .collect();
    if scope == EdgeScope::All {
        let defined: HashSet<&str> = lookups.functions.iter().map(|(_, n)| &**n).collect();
        let defined_bsl: HashSet<String> = lookups
            .functions
            .par_iter()
            .filter(|(path, _)| is_bsl_module(std::path::Path::new(&**path)))
            .map(|(_, name)| name.to_lowercase())
            .filter(|name| platform.contains(name))
            .collect();
        for e in matched {
            if !defined.contains(&*e.callee) && !defined_bsl.contains(&e.callee.to_lowercase()) {
                e.fate = Fate::Platform;
            }
        }
        return Ok(());
    }
    // Страховка от прежней пометки. Если у ребра уже есть строка `platform`
    // (осталась от прошлого прохода, пока файл ещё не переиндексировали), то
    // смена класса упрётся в UNIQUE по (caller, callee, call_type) — именно так
    // падало точечное обновление надстройки. Ребро одно и то же, две строки о
    // нём противоречат друг другу: снимаем пометку, запись поставит её заново.
    let mut stale = conn.prepare(
        "DELETE FROM proc_call_graph WHERE repo = ?1 AND caller_proc_key = ?2 \
           AND callee_proc_name = ?3 AND call_type = 'platform'",
    )?;
    let mut paths = conn.prepare(
        "SELECT f.path FROM functions p JOIN files f ON f.id = p.file_id WHERE p.name = ?1",
    )?;
    let mut known: HashMap<String, bool> = HashMap::new();
    for e in &mut matched {
        stale.execute(params![REPO_DEFAULT, e.caller_key(), &*e.callee])?;
        if !known.contains_key(&*e.callee) {
            let mut defined = false;
            for name in code_index_core::storage::bsl_spellings(conn, "function", &e.callee)? {
                let mut rows = paths.query([&name])?;
                while let Some(row) = rows.next()? {
                    let path = row.get_ref(0)?.as_str()?;
                    if name == *e.callee || is_bsl_module(std::path::Path::new(path)) {
                        defined = true;
                        break;
                    }
                }
            }
            known.insert(e.callee.to_string(), defined);
        }
        if !known[&*e.callee] {
            e.fate = Fate::Platform;
        }
    }
    Ok(())
}

/// Отсев рёбер без адреса: платформенный балласт и объектные вызовы.
///
/// Защиты от потери реальных рёбер:
///   * отсеиваются только рёбра без адреса — резолвленные в реальную процедуру
///     сохраняются;
///   * имя, экспортное где-либо в конфигурации, балластом не считается;
///   * объектные вызовы щадят имена общих модулей (правило (в)) и, при одной
///     точке, коллекции метаданных (правило (г)).
fn prune_unresolved(
    conn: &rusqlite::Connection,
    lookups: &Lookups,
    edges: &mut [Edge],
) -> Result<()> {
    // Имена ищутся в справочнике экспортных, только если встречаются среди вызовов: при
    // точечной правке вызовов немного, а поиск без учёта регистра недёшев.
    let known: HashSet<String> = PLATFORM_BALAST.iter().map(|n| n.to_lowercase()).collect();
    let used: HashSet<String> = edges
        .par_iter()
        .filter(|e| e.open())
        .map(|e| {
            let method = e.callee.split_once('.').map_or(&*e.callee, |(_, m)| m);
            method.to_lowercase()
        })
        .filter(|name| known.contains(name))
        .collect();
    let mut balast = NameSet::default();
    let mut exported =
        conn.prepare("SELECT EXISTS (SELECT 1 FROM exported_procs WHERE repo = ?1 AND name = ?2)")?;
    for name in PLATFORM_BALAST {
        if !used.contains(&name.to_lowercase()) {
            continue;
        }
        // Точное имя ищется одним обращением к индексу, другие написания — десятками.
        if exported.query_row(params![REPO_DEFAULT, name], |r| r.get::<_, bool>(0))? {
            continue;
        }
        if code_index_core::storage::bsl_spellings(conn, "export", name)?.is_empty() {
            balast.insert(name);
        } else {
            balast.exact.insert((*name).to_owned());
        }
    }
    let collections = NameSet::of(METADATA_COLLECTIONS);
    edges
        .par_iter_mut()
        .filter(|e| e.open() && !e.callee.starts_with(RESULT_CALL_PREFIX))
        .for_each(|e| {
            let dropped = match e.callee.split_once('.') {
                None => balast.has(e, &e.callee),
                Some((receiver, method)) if !method.contains('.') => {
                    let collection = collections.has(e, receiver);
                    let module = lookups.common_modules.has(e, receiver)
                        && !lookups.is_shadowed(e, receiver);
                    balast.has(e, method) || !(collection || module)
                }
                Some((receiver, method)) => {
                    // Больше одной точки — объектная цепочка или платформенный
                    // метод менеджера, не найденный правилом (г).
                    balast.has(e, method) || !lookups.common_modules.has(e, receiver)
                }
            };
            if dropped {
                e.fate = Fate::Dropped;
            }
        });
    Ok(())
}
