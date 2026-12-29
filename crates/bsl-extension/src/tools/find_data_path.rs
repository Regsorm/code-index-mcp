// MCP-tool `find_data_path` — путь между двумя объектами в графе связей данных.
//
// Аналог `find_path` (граф вызовов), но по таблице `data_links`: ищет цепочку
// ссылочных связей от объекта `from` до объекта `to`. Отвечает на вопрос
// «как связаны эти две сущности по данным» — например, путь от
// Document.РеализацияТоваровУслуг до Catalog.Контрагенты.
//
// Возвращает первый найденный путь (BFS) длиной до max_depth — массив рёбер.
// Терминальные `*`-узлы (is_universal) не разворачиваются дальше. С
// `through_defined_types=true` путь от `*DefinedType.X` продолжается составом
// определяемого типа; по умолчанию нет — у части источников обход через
// состав типов посещает в разы больше узлов. Без параметра ответ говорит,
// когда путь через тип мог бы найтись или точно короче найденного.

use std::future::Future;
use std::pin::Pin;

use code_index_core::extension::{CatalogEntry, IndexTool, ToolContext};
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

pub struct FindDataPathTool;

impl IndexTool for FindDataPathTool {
    fn name(&self) -> &str {
        "find_data_path"
    }

    fn description(&self) -> &str {
        "Ищет путь в графе связей данных (data_links) от объекта 'from' до \
         объекта 'to' по ссылочным реквизитам/измерениям. Возвращает первый \
         найденный путь (BFS) длиной до max_depth (по умолчанию 4) — массив \
         рёбер from_object/from_path/to_object. Пустой путь, если связи нет. \
         Ребро в '*DefinedType.X' (реквизит типа «определяемый тип») по умолчанию \
         конец пути; с through_defined_types=true путь продолжается составом типа: \
         следующее ребро идёт от 'DefinedType.X' с link_kind='defined_type_content' \
         и считается отдельным шагом. Без параметра ответ говорит об этом \
         (defined_types_skipped) и даёт вызов с through_defined_types=true: если \
         путь не найден, а у встреченного типа есть объект состава, которого \
         обход не посетил, или сам тип — цель; если путь найден, а через \
         встреченный тип он точно короче (цель — сам тип или входит в его \
         состав). Если обход упёрся в max_depth, отсутствие признака путь через \
         тип не исключает. from_found/to_found — есть ли конец в перечне метаданных \
         или узлом графа связей ('*CatalogRef' и т.п.); при false путь не найдётся \
         ни при какой max_depth, и советов про глубину и типы ответ не даёт. \
         For BSL/1C repositories only."
    }

    fn catalog_entry(&self) -> Option<CatalogEntry> {
        Some(CatalogEntry {
            group: "metadata",
            summary: "Путь между двумя объектами по ссылочным реквизитам",
            example: json!({"from": "Document.SalesOrder", "to": "Catalog.Customer"}),
        })
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Алиас репозитория" },
                "from": {
                    "type": "string",
                    "description": "Объект-источник, например 'Document.РеализацияТоваровУслуг'"
                },
                "to": {
                    "type": "string",
                    "description": "Объект-цель, например 'Catalog.Контрагенты'"
                },
                "max_depth": {
                    "type": "integer",
                    "description": "Максимальная длина пути (число рёбер). По умолчанию 4.",
                    "default": 4,
                    "minimum": 1,
                    "maximum": 8
                },
                "through_defined_types": {
                    "type": "boolean",
                    "description": "Продолжать путь через состав определяемых типов \
                        ('*DefinedType.X' → 'DefinedType.X' → объект типа). По умолчанию false: \
                        у части источников обход через типы посещает в разы больше узлов.",
                    "default": false
                }
            },
            "required": ["repo", "from", "to"]
        })
    }

    fn applicable_languages(&self) -> Option<&'static [&'static str]> {
        Some(&["bsl"])
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext<'a>,
    ) -> Pin<Box<dyn Future<Output = Value> + Send + 'a>> {
        Box::pin(async move {
            let from = match args.get("from").and_then(|v| v.as_str()) {
                Some(s) => crate::code_usages::normalize_object_ref(s).into_owned(),
                None => {
                    return crate::tools::wrap_error(json!({
                        "error": "missing required parameter 'from' (string)"
                    }));
                }
            };
            let to = match args.get("to").and_then(|v| v.as_str()) {
                Some(s) => crate::code_usages::normalize_object_ref(s).into_owned(),
                None => {
                    return crate::tools::wrap_error(json!({
                        "error": "missing required parameter 'to' (string)"
                    }));
                }
            };
            let max_depth: i64 = args
                .get("max_depth")
                .and_then(|v| v.as_i64())
                .unwrap_or(4)
                .clamp(1, 8);
            let through_types = args
                .get("through_defined_types")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let storage = match ctx.storage.get().await {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(serde_json::json!({
                        "error": format!("storage pool: {}", e)
                    }));
                }
            };
            let conn = storage.conn();

            // Оба конца приводим к записи из конфигурации: с иным регистром
            // кириллицы обход стартовал от несуществующего узла и отвечал
            // «пути нет» — неотличимо от честного отсутствия пути.
            let namesakes = crate::tools::external_namesakes(conn, &from);
            let (from, from_in_metadata) = crate::tools::resolve_object_or_external(conn, &from);
            let (to, to_in_metadata) = crate::tools::resolve_object_or_external(conn, &to);

            // BFS с visited-set: каждый узел разворачивается ровно один
            // раз, поэтому обход ограничен достижимым подграфом (тысячи
            // узлов), а не числом путей (на плотном циклическом графе связей
            // 1С их миллионы). Возвращаем кратчайший по числу рёбер путь
            // from -> to. Терминальные *-узлы (is_universal) исходящих рёбер
            // не имеют, поэтому не разворачиваются естественным образом.
            // С `through_defined_types` исключение — определяемый тип: см.
            // `node_key`.
            // Seek по (repo, from_object) на каждом шаге обеспечивает ANALYZE
            // (см. run_index_extras).
            struct Edge {
                from_object: String,
                from_path: String,
                to_object: String,
                link_kind: String,
            }

            let mut stmt = match conn.prepare(
                "SELECT from_object, from_path, to_object, link_kind \
                 FROM data_links WHERE repo = ?1 AND from_object = ?2",
            ) {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(
                        json!({ "error": format!("database error: {}", e) }),
                    );
                }
            };

            // Узел обхода — тоже из конфигурации: `*DefinedType.участник` в
            // перечне не найдётся, а `DefinedType.участник` приводится к канону.
            // Имя без звёздочки к канону уже приведено выше.
            let step = |name: &str| -> String {
                if through_types {
                    node_key(name).to_string()
                } else {
                    name.to_string()
                }
            };
            let traversal_key = |name: &str| match node_key(name) {
                // Обобщённого узла (`*CatalogRef`) в перечне нет: его имя — из графа.
                key if key.len() == name.len() && name.starts_with('*') => conn
                    .query_row(
                        "SELECT to_object FROM data_links \
                         WHERE repo = 'default' AND to_object_key = ?1 LIMIT 1",
                        [crate::tools::name_key(name)],
                        |r| r.get(0),
                    )
                    .unwrap_or_else(|_| name.to_string()),
                key if key.len() == name.len() => name.to_string(),
                key if through_types => crate::tools::canonical_object_name(conn, key),
                key => format!("*{}", crate::tools::canonical_object_name(conn, key)),
            };
            let from_key = traversal_key(&from);
            let to_key = traversal_key(&to);

            // Конец пути существует, если он есть в перечне либо узлом графа
            // связей: обобщённые `*CatalogRef`, `*DefinedType.X` и подчинённые
            // узлы в перечень не входят. Неизвестный конец — опечатка, и
            // совет увеличить max_depth здесь вреден.
            let node_exists = |names: &[&str]| -> rusqlite::Result<bool> {
                for name in names {
                    for sql in [
                        "SELECT EXISTS(SELECT 1 FROM data_links WHERE repo = 'default' AND from_object = ?1)",
                        "SELECT EXISTS(SELECT 1 FROM data_links WHERE repo = 'default' AND to_object = ?1)",
                    ] {
                        if conn.query_row(sql, [name], |r| r.get::<_, bool>(0))? {
                            return Ok(true);
                        }
                    }
                }
                Ok(false)
            };
            let starred_to = format!("*{to_key}");
            // `*DefinedType.x` в другом регистре: тип есть в перечне как
            // `DefinedType.X`.
            let in_metadata = |name: &str, found: bool| {
                found
                    || (node_key(name).len() != name.len()
                        && crate::tools::resolve_object(conn, node_key(name)).1)
            };
            // Допустимый обобщённый узел (`*CatalogRef`, `*AnyRef`, `*Multiple`)
            // известен и без рёбер в этой конфигурации: это вид типа, а не
            // имя, которое можно написать с опечаткой.
            let ends = node_exists(&[from.as_str(), from_key.as_str()]).and_then(|from_node| {
                node_exists(&[to.as_str(), to_key.as_str(), starred_to.as_str()]).map(|to_node| {
                    (
                        in_metadata(&from, from_in_metadata) || from_node || is_generic_node(&from),
                        in_metadata(&to, to_in_metadata) || to_node || is_generic_node(&to),
                    )
                })
            });
            let (from_found, to_found) = match ends {
                Ok(v) => v,
                Err(e) => {
                    return crate::tools::wrap_error(
                        json!({ "error": format!("database error: {}", e) }),
                    );
                }
            };
            // Цель — сам определяемый тип: без параметра `DefinedType.X` по ребру
            // реквизита не достигается.
            let to_type = (!through_types && is_defined_type(&to))
                .then(|| crate::tools::canonical_object_name(conn, node_key(&to)));
            let mut visited: HashSet<String> = HashSet::new();
            let mut parent: HashMap<String, Edge> = HashMap::new();
            let mut queue: VecDeque<(String, i64)> = VecDeque::new();
            visited.insert(from_key.clone());
            queue.push_back((from_key.clone(), 0));
            for name in &namesakes {
                if visited.insert(name.clone()) {
                    queue.push_back((name.clone(), 0));
                }
            }
            let mut reached = false;
            let mut db_err: Option<String> = None;
            // Были ли узлы, которые мы отказались разворачивать из-за max_depth.
            // Без этого признака «пути нет» неотличимо от «не хватило шагов».
            let mut depth_exhausted = false;
            // Без `through_defined_types` узел `*DefinedType.X` — конец пути.
            let mut target_stmt = match conn.prepare(
                "SELECT 1 FROM data_links WHERE repo = ?1 AND from_object = ?2 \
                 AND link_kind = 'defined_type_content' AND to_object = ?3",
            ) {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(
                        json!({ "error": format!("database error: {}", e) }),
                    );
                }
            };
            let mut checked_types: HashSet<String> = HashSet::new();
            // Есть ли цель в составе типа; `None` — тип уже встречался: обход
            // идёт по слоям, и первая встреча дала меньшую глубину.
            let mut target_in_type = |key: &str| -> rusqlite::Result<Option<bool>> {
                if !checked_types.insert(key.to_string()) {
                    return Ok(None);
                }
                target_stmt
                    .exists(params!["default", key, &to_key])
                    .map(Some)
            };
            // `met_types` — встреченные типы и длина пути через тип до объекта
            // состава (глубина узла плюс шаг в состав), в порядке обхода; тип
            // без ссылочного состава (строка, число) отсеивает `open_type_len`.
            // Тип, уже пройденный как `DefinedType.X` (например, из состава
            // подсистемы), ничего не добавляет, если он не цель.
            let mut met_types: Vec<(String, i64)> = Vec::new();
            // Длина пути до цели-типа (без шага в состав).
            let mut to_type_len: Option<i64> = None;
            // Точная длина пути через встреченный тип и сам тип — когда цель
            // и есть этот тип или входит в его состав. Только это даёт признак
            // у найденного пути: нижняя граница через любой тип у найденного
            // пути почти всегда ложная тревога.
            let mut shorter: Option<(i64, String)> = None;
            if !through_types && node_key(&from).len() != from.len() {
                let key = crate::tools::canonical_object_name(conn, node_key(&from));
                // Рёбер из `*DefinedType.X` нет, путь от него не находится:
                // нужна только нижняя граница.
                match target_in_type(&key) {
                    Ok(_) => met_types.push((key, 1)),
                    Err(e) => {
                        return crate::tools::wrap_error(
                            json!({ "error": format!("database error: {}", e) }),
                        );
                    }
                }
            }

            'bfs: while let Some((node, depth)) = queue.pop_front() {
                if depth >= max_depth {
                    depth_exhausted = true;
                    continue;
                }
                let rows = stmt.query_map(params!["default", &node], |r| {
                    Ok(Edge {
                        from_object: r.get(0)?,
                        from_path: r.get(1)?,
                        to_object: r.get(2)?,
                        link_kind: r.get(3)?,
                    })
                });
                let rows = match rows {
                    Ok(r) => r,
                    Err(err) => {
                        db_err = Some(format!("{}", err));
                        break 'bfs;
                    }
                };
                for edge in rows {
                    let edge = match edge {
                        Ok(ed) => ed,
                        Err(err) => {
                            db_err = Some(format!("{}", err));
                            break 'bfs;
                        }
                    };
                    let nxt = step(&edge.to_object);
                    let type_depth = depth + 1;
                    let key = node_key(&nxt);
                    // Цель `*DefinedType.X`, а тип встречен как `DefinedType.X`
                    // (из состава подсистемы): с параметром это один узел.
                    if !through_types && to_type.as_deref() == Some(key) {
                        to_type_len.get_or_insert(type_depth);
                        if shorter.as_ref().is_none_or(|(len, _)| *len > type_depth) {
                            shorter = Some((type_depth, key.to_string()));
                        }
                    } else if !through_types && key.len() != nxt.len() && !visited.contains(key) {
                        match target_in_type(key) {
                            Ok(Some(has_target)) => {
                                let len = type_depth + 1;
                                if has_target && shorter.as_ref().is_none_or(|(l, _)| *l > len) {
                                    shorter = Some((len, key.to_string()));
                                }
                                met_types.push((key.to_string(), len));
                            }
                            Ok(None) => {}
                            Err(err) => {
                                db_err = Some(format!("{}", err));
                                break 'bfs;
                            }
                        }
                    }
                    if nxt == to_key {
                        parent.insert(nxt, edge);
                        reached = true;
                        break 'bfs;
                    }
                    if visited.insert(nxt.clone()) {
                        parent.insert(nxt.clone(), edge);
                        queue.push_back((nxt, depth + 1));
                    }
                }
            }

            if let Some(err) = db_err {
                return crate::tools::wrap_error(
                    json!({ "error": format!("database error: {}", err) }),
                );
            }

            let result_value = if reached {
                let mut edges: Vec<Value> = Vec::new();
                let mut cur = to_key.clone();
                while let Some(edge) = parent.get(&cur) {
                    edges.push(json!({
                        "from_object": edge.from_object,
                        "from_path": edge.from_path,
                        "to_object": edge.to_object,
                        "link_kind": edge.link_kind,
                    }));
                    let prev = step(&edge.from_object);
                    if prev == from_key {
                        break;
                    }
                    cur = prev;
                }
                edges.reverse();
                let path_len = edges.len() as i64;
                // У тёзок путь может начаться не от самой полной.
                let start = edges
                    .first()
                    .filter(|_| !namesakes.is_empty())
                    .map_or_else(|| json!(from), |edge| edge["from_object"].clone());
                let mut value = json!({ "from": start, "to": to, "found": true, "path": edges });
                // Через встреченный тип путь точно короче найденного обходного.
                if let Some((len, ty)) = shorter.filter(|(len, _)| *len < path_len) {
                    value["defined_types_skipped"] = json!(true);
                    value["hint"] = json!(format!(
                        "Путь найден без состава определяемых типов; через '{}' он \
                         короче: {} шаг(а) вместо {}. С through_defined_types — 1 вызов:\n{}",
                        ty,
                        len,
                        path_len,
                        types_call(ctx.repo, &from, &to, max_depth)
                    ));
                }
                value
            } else {
                // Обход мог упереться в max_depth — тогда «пути нет» означает лишь
                // «не досмотрели». Даём и признак, и готовый следующий вызов:
                // без них модель делает вывод «связи между объектами не существует».
                let mut value = json!({
                    "from": from, "to": to, "found": false, "path": [],
                    "max_depth": max_depth, "depth_exhausted": depth_exhausted,
                    "visited_nodes": visited.len(),
                });
                if depth_exhausted && max_depth < 8 {
                    let mut args = vec![
                        ("repo", json!(ctx.repo)),
                        ("from", json!(&from)),
                        ("to", json!(&to)),
                        ("max_depth", json!((max_depth + 2).min(8))),
                    ];
                    // Режим обхода сохраняется: иначе вызов из подсказки
                    // молча возвращается к обходу без состава типов.
                    if through_types {
                        args.push(("through_defined_types", json!(true)));
                    }
                    let call = code_index_core::mcp::cap::next_call_hint("find_data_path", &args);
                    value["hint"] = json!(format!(
                        "Пути в пределах {} шагов нет, но обход упёрся в эту границу — \
                         «пути не существует» отсюда НЕ следует. Глубже — 1 вызов:\n{}",
                        max_depth, call
                    ));
                }
                let via_types = match open_type_len(conn, &met_types, &visited, to_type_len) {
                    Ok(v) => v,
                    Err(e) => {
                        return crate::tools::wrap_error(
                            json!({ "error": format!("database error: {}", e) }),
                        );
                    }
                };
                // Путь через тип, встреченный на последнем шаге, в ту же глубину
                // не помещается: вызов с типами тогда сразу глубже.
                if let Some(types_depth) = via_types.and_then(|v| types_depth(v, max_depth)) {
                    // Состав типа в обход не входил: путь мог идти через него.
                    let note = format!(
                        "Путь через состав определяемых типов ('*DefinedType.X') не \
                         проверялся: без through_defined_types тип — конец пути. \
                         С ним — 1 вызов:\n{}",
                        types_call(ctx.repo, &from, &to, types_depth)
                    );
                    value["defined_types_skipped"] = json!(true);
                    // Вызов с типами — первым: путь через состав типа бывает
                    // короче, а более глубокий обход без него находит окольный.
                    value["hint"] = match value["hint"].as_str() {
                        Some(depth) => json!(format!("{note}\n{depth}")),
                        None => json!(note),
                    };
                }
                value
            };
            let mut result_value = result_value;
            crate::tools::note_namesakes(&mut result_value, &namesakes);
            result_value["from_found"] = json!(from_found);
            result_value["to_found"] = json!(to_found);
            if !from_found || !to_found {
                // Советы глубже или через типы для неизвестного конца вредны:
                // заменяем их указанием на имя.
                if let Some(obj) = result_value.as_object_mut() {
                    obj.remove("defined_types_skipped");
                }
                let mut unknown = Vec::new();
                for (found, side, name) in [(from_found, "from", &from), (to_found, "to", &to)] {
                    if !found {
                        result_value[format!("{side}_did_you_mean")] =
                            json!(crate::tools::similar_object_names(conn, name));
                        unknown.push(format!("'{name}'"));
                    }
                }
                result_value["hint"] = json!(format!(
                    "{} нет ни в перечне метаданных, ни в графе связей: путь не найдётся \
                     ни при какой max_depth. Проверьте тип и имя ('<Тип>.<Имя>'); похожие — \
                     в *_did_you_mean.",
                    unknown.join(" и ")
                ));
            }
            crate::tools::wrap_with_meta("find_data_path", result_value, Vec::new())
        })
    }
}

/// Нижняя граница длины пути через тип для ненайденного пути: цель-тип или
/// первый встреченный тип, у которого есть объект состава вне посещённых. Тип,
/// весь состав которого обход уже посетил, вызову с параметром ничего нового
/// не даёт. Объект состава, посещённый глубже, чем через тип, тоже считается
/// пройденным: тогда признака нет, хотя путь через тип мог бы найтись.
fn open_type_len(
    conn: &rusqlite::Connection,
    met_types: &[(String, i64)],
    visited: &HashSet<String>,
    to_type_len: Option<i64>,
) -> rusqlite::Result<Option<i64>> {
    let mut best = to_type_len;
    let mut stmt = conn.prepare(
        "SELECT to_object FROM data_links WHERE repo = 'default' AND from_object = ?1 \
         AND link_kind = 'defined_type_content'",
    )?;
    // Типы идут в порядке обхода: длины не убывают.
    for (key, len) in met_types {
        if best.is_some_and(|b| b <= *len) {
            break;
        }
        let mut rows = stmt.query(params![key])?;
        while let Some(row) = rows.next()? {
            if !visited.contains(&row.get::<_, String>(0)?) {
                best = Some(*len);
                break;
            }
        }
    }
    Ok(best)
}

/// Глубина вызова с типами для ненайденного пути: та же, если путь через тип
/// (не короче `via`) в неё помещается, иначе на два шага глубже, до предела 8.
fn types_depth(via: i64, max_depth: i64) -> Option<i64> {
    if via <= max_depth {
        Some(max_depth)
    } else if max_depth < 8 {
        Some((max_depth + 2).min(8))
    } else {
        None
    }
}

/// Вызов `find_data_path` с проходом через состав определяемых типов.
fn types_call(repo: &str, from: &str, to: &str, max_depth: i64) -> String {
    code_index_core::mcp::cap::next_call_hint(
        "find_data_path",
        &[
            ("repo", json!(repo)),
            ("from", json!(from)),
            ("to", json!(to)),
            ("max_depth", json!(max_depth)),
            ("through_defined_types", json!(true)),
        ],
    )
}

/// Имя определяемого типа, со звёздочкой или без; вид — без учёта регистра.
fn is_defined_type(object: &str) -> bool {
    const KIND: &str = "DefinedType.";
    object
        .strip_prefix('*')
        .unwrap_or(object)
        .get(..KIND.len())
        .is_some_and(|kind| kind.eq_ignore_ascii_case(KIND))
}

/// Обобщённый узел графа связей, который пишет разбор типов реквизитов
/// (`classify_type`): `*AnyRef`, `*Multiple` (свёрнутый составной тип) и
/// `*<Вид>Ref` для ссылочного вида платформы (`*CatalogRef`,
/// `*DocumentRef`, `*AnyIBRef` — любая ссылка информационной базы).
/// `*DefinedType.X` сюда не входит: он существует, только если тип есть в
/// перечне.
fn is_generic_node(object: &str) -> bool {
    const REF_KINDS: &[&str] = &[
        "AnyIB",
        "Catalog",
        "Document",
        "Enum",
        "ChartOfCharacteristicTypes",
        "ChartOfAccounts",
        "ChartOfCalculationTypes",
        "BusinessProcess",
        "BusinessProcessRoutePoint",
        "Task",
        "ExchangePlan",
    ];
    match object.strip_prefix('*') {
        Some("AnyRef" | "Multiple") => true,
        Some(rest) => rest
            .strip_suffix("Ref")
            .is_some_and(|kind| REF_KINDS.contains(&kind)),
        None => false,
    }
}

/// Узел обхода для объекта из `data_links`. Реквизит типа «определяемый тип»
/// ведёт в обобщённый узел `*DefinedType.X`, а состав типа записан рёбрами
/// `defined_type_content` от `DefinedType.X` (без звёздочки). С
/// `through_defined_types` обход ведётся по имени без звёздочки — иначе путь
/// обрывался на типе, хотя объект из его состава достижим. Без параметра по
/// этому имени проверяется, был ли путь через тип. Вид сравнивается без учёта
/// регистра: так пишут и `from`, и `to`.
fn node_key(object: &str) -> &str {
    const KIND: &str = "DefinedType.";
    match object.strip_prefix('*') {
        Some(rest)
            if rest
                .get(..KIND.len())
                .is_some_and(|kind| kind.eq_ignore_ascii_case(KIND)) =>
        {
            rest
        }
        _ => object,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_depth_fits_or_goes_deeper_up_to_eight() {
        assert_eq!(types_depth(2, 4), Some(4));
        assert_eq!(types_depth(4, 4), Some(4));
        assert_eq!(types_depth(2, 1), Some(3));
        assert_eq!(types_depth(8, 7), Some(8));
        assert_eq!(types_depth(9, 8), None);
    }

    #[test]
    fn description_and_schema_match_the_answer() {
        let tool = FindDataPathTool;
        let text = tool.description();
        assert!(text.contains("through_defined_types=true"), "{text}");
        assert!(text.contains("defined_types_skipped"), "{text}");
        let schema = tool.input_schema();
        let param = &schema["properties"]["through_defined_types"];
        assert_eq!(param["type"], json!("boolean"), "{schema}");
        assert_eq!(param["default"], json!(false), "{schema}");
    }

    #[test]
    fn defined_type_kind_ignores_case_and_star() {
        assert!(is_defined_type("*definedtype.Инн"));
        assert!(is_defined_type("DefinedType.Инн"));
        assert!(!is_defined_type("Catalog.Инн"));
        assert_eq!(node_key("*definedType.Инн"), "definedType.Инн");
        assert_eq!(node_key("*CatalogRef"), "*CatalogRef");
    }

    /// Определяемый тип и обобщённый узел как конец пути находятся в любом регистре (#234).
    #[tokio::test]
    async fn defined_type_target_ignores_case() {
        let storage = code_index_core::storage::Storage::open_in_memory().unwrap();
        storage
            .apply_schema_extensions(crate::schema::SCHEMA_EXTENSIONS)
            .unwrap();
        storage
            .conn()
            .execute_batch(
                "INSERT INTO metadata_objects (repo, full_name, full_name_key, meta_type, name) VALUES
                     ('default', 'Document.Акт', 'document.акт', 'Document', 'Акт'),
                     ('default', 'DefinedType.Инн', 'definedtype.инн', 'DefinedType', 'Инн');
                 INSERT INTO data_links
                     (repo, from_object, from_path, to_object, to_object_key, link_kind) VALUES
                     ('default', 'Document.Акт', 'ИНН', '*DefinedType.Инн', '*definedtype.инн', 'attr'),
                     ('default', 'Document.Акт', 'Предмет', '*CatalogRef', '*catalogref', 'attr');",
            )
            .unwrap();
        let pool = code_index_core::storage::StoragePool::single(storage);
        for to in [
            "*DefinedType.Инн",
            "*definedtype.ИНН",
            "*DEFINEDTYPE.инн",
            "*CATALOGref",
        ] {
            let ctx = ToolContext {
                repo: "default",
                root_path: None,
                language: Some("bsl"),
                storage: &pool,
            };
            let args = json!({ "from": "document.АКТ", "to": to });
            let res = FindDataPathTool.execute(args, ctx).await;
            assert_eq!(res["result"]["found"], true, "{to}: {res}");
        }
    }
}
