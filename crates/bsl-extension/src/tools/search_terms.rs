// MCP-tool `search_terms` — поиск процедур 1С по бизнес-терминам через
// FTS5 на колонке `procedure_enrichment.terms`.
//
// Это «оффлайновый семантический канал» из карточки 261:
//   * не требует embedder и интернета;
//   * работает по уже накопленным termам (заполняются командой
//     `bsl-indexer enrich`);
//   * NULL/отсутствующие записи просто не находятся — это ожидаемое
//     поведение progressive enhancement, а не баг.
//
// Под feature `enrichment` НЕ помещается. Сама таблица
// `procedure_enrichment` создаётся schema_extensions всегда, и tool
// просто ничего не находит, если она пуста (returns `{"results": []}`).
// Зачем держать tool вне feature: search_terms — read-only, без
// HTTP-клиента; полезен и в публичных сборках bsl-indexer без enrichment
// (на VM RAG, где enrichment мог отрабатывать на другой машине, а
// здесь только индекс с готовыми termами).

use code_index_core::mcp::page;
use std::future::Future;
use std::pin::Pin;

use code_index_core::extension::{CatalogEntry, IndexTool, ToolContext};
use rusqlite::params;
use serde_json::{json, Value};

pub struct SearchTermsTool;

/// Сколько лучших по BM25 совпадений пересортировывается по [`relevance`].
const RERANK_POOL: i64 = 1000;

/// Меньше — выше в выдаче: слов запроса не нашлось в термах, не нашлось в имени
/// процедуры, лишних слов в имени.
type Relevance = (usize, usize, usize);

/// BM25 снижает оценку длинным строкам, и процедура с подробным комментарием уходила
/// ниже одноимённой без комментария (#182). Поэтому сначала считаются сами совпадения,
/// имя важнее комментария, а BM25 решает при равенстве.
fn relevance(words: &[String], proc_key: &str, terms: &str) -> Relevance {
    if words.is_empty() {
        return (0, 0, 0);
    }
    let name = proc_key.rsplit("::").next().unwrap_or(proc_key);
    let name_words = crate::terms::split_identifier(name);
    let name_text = name_words.join(" ");
    let missed = |text: &str| words.iter().filter(|w| !text.contains(w.as_str())).count();
    let extra = name_words
        .iter()
        .filter(|n| !words.iter().any(|w| n.contains(w.as_str())))
        .count();
    (missed(terms), missed(&name_text), extra)
}

impl IndexTool for SearchTermsTool {
    fn name(&self) -> &str {
        "search_terms"
    }

    fn description(&self) -> &str {
        "ПЕРВЫЙ выбор для поиска «где в конфигурации реализован функционал X»: ищет \
         процедуры 1С по словам, а не по точному написанию идентификатора. Термы \
         заполняются механически при индексации: слова имени процедуры \
         (CamelCase-сплит: УточнитьДанныеПоШтрихкоду → уточнить данные по штрихкоду), \
         имя и СИНОНИМ объекта-владельца (русское представление ↔ английский \
         идентификатор), комментарий над процедурой. КАК СПРАШИВАТЬ: 1-3 ключевых \
         слова — 'штрихкод', 'резерв склад', 'расчет цен'. Слова объединяются по ИЛИ, \
         сверху те, где совпало больше слов и слова есть в имени процедуры; НЕ нужно \
         угадывать точную фразу. Слово ищется подстрокой от 3 символов ('штрихкод' \
         найдёт 'ПоШтрихкоду'), другую форму слова даёт только общая основа: пишите \
         'отправ', а не 'отправка'. Регистр и ё/е не важны. Явный \
         FTS-синтаксис (AND/OR/NOT/\"фраза\") тоже поддержан. Возвращает {proc_key, \
         terms, score}; proc_key = '<путь>::<имя процедуры>' — тело дальше брать \
         через get_function. Точное написание символа известно → \
         get_function/find_symbol; regex по коду → grep_body/grep_code. \
         For BSL/1C repositories only."
    }

    fn catalog_entry(&self) -> Option<CatalogEntry> {
        Some(CatalogEntry {
            group: "search",
            summary: "Процедуры 1С по смыслу: слова вместо точного имени",
            example: json!({"query": "process order"}),
        })
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "repo": {
                    "type": "string",
                    "description": "Алиас репозитория (из --path alias=dir или daemon.toml)"
                },
                "query": {
                    "type": "string",
                    "description": "FTS5-запрос: 'скидки' / 'товары AND склад' / '\"приём заказа\"' / 'отправ'"
                },
                "limit": {
                    "type": "integer",
                    "description": "Максимум результатов. По умолчанию 20.",
                    "default": 20,
                    "minimum": 1,
                    "maximum": 200
                },
                "offset": crate::tools::offset_schema()
            },
            "required": ["repo", "query"]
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
            let query = match args.get("query").and_then(|v| v.as_str()) {
                Some(s) if !s.trim().is_empty() => s.to_string(),
                _ => {
                    return crate::tools::wrap_error(json!({
                        "error": "missing or empty parameter 'query' (string)"
                    }));
                }
            };
            // Серверное переписывание запроса (поймано бенчем 2026-06-10):
            // многословный запрос без явных операторов в FTS5 — неявный AND,
            // на коротких термах почти всегда 0 совпадений. Переписываем в OR
            // по словам (BM25 поднимет строки с бОльшим числом совпадений) +
            // свёртка ё→е (термы нормализованы так же, см. terms::fold_text).
            // Явный FTS-синтаксис (AND/OR/NOT/кавычки/скобки/префикс*)
            // пропускаем как есть, только с ё→е.
            let has_ops = query.contains(" AND ")
                || query.contains(" OR ")
                || query.contains(" NOT ")
                || query.contains('"')
                || query.contains('(')
                || query.contains('*');
            // Слова короче 3 символов триграммами не ищутся — отбрасываем.
            let words: Vec<String> = if has_ops {
                Vec::new()
            } else {
                crate::terms::fold_text(&query)
                    .split_whitespace()
                    .filter(|w| w.chars().count() >= 3)
                    .map(str::to_string)
                    .collect()
            };
            let fts_query = if has_ops {
                query.replace('ё', "е").replace('Ё', "Е")
            } else if words.is_empty() {
                crate::terms::fold_text(&query)
            } else {
                let quoted: Vec<String> = words.iter().map(|w| format!("\"{w}\"")).collect();
                quoted.join(" OR ")
            };
            let limit: i64 = args
                .get("limit")
                .and_then(|v| v.as_i64())
                .unwrap_or(20)
                .clamp(1, 200);

            let storage = match ctx.storage.get().await {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(serde_json::json!({
                        "error": format!("storage pool: {}", e)
                    }));
                }
            };
            let conn = storage.conn();

            // FTS5 поиск по terms + JOIN с procedure_enrichment для proc_key,
            // signature. Фильтрация по repo идёт ПОСЛЕ FTS-матча (FTS-индекс
            // не разделён по repo — это компромисс: один FTS на всю БД проще
            // в обслуживании, на масштабе УТ ~313к процедур latency
            // ~единицы мс).
            //
            // ORDER BY rank — стандартное FTS5-ранжирование (BM25). Меньше
            // — лучше; в выводе отдаём как `score` для прозрачности LLM.
            // Обычный запрос берёт с запасом и пересортировывает (`relevance`).
            // При равных оценках порядок задаёт proc_key: номера строк зависят от
            // того, какой поток раньше закончил разбор, и меняются с каждой перестройкой.
            // Совпадений бывают десятки тысяч, поэтому имя достаётся только строкам,
            // которые проходят по оценке: `edge` — оценка последней из них.
            let sql = "
                WITH hit AS MATERIALIZED (
                    SELECT rowid AS id, rank AS score
                    FROM fts_procedure_enrichment
                    WHERE terms MATCH ?2
                ), edge AS MATERIALIZED (
                    SELECT max(score) AS score
                    FROM (SELECT score FROM hit ORDER BY score LIMIT ?3)
                )
                SELECT pe.proc_key, pe.terms, pe.signature, hit.score
                FROM hit
                JOIN procedure_enrichment pe ON pe.id = hit.id
                WHERE pe.repo = ?1 AND hit.score <= (SELECT score FROM edge)
                ORDER BY hit.score, pe.proc_key
                LIMIT ?3
            ";

            let mut stmt = match conn.prepare(sql) {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(json!({
                        "error": format!("prepare: {}", e)
                    }))
                }
            };
            // Репо-колонка в per-repo БД всегда 'default' (см. index_extras::REPO_DEFAULT);
            // ctx.repo — алиас маршрутизации, в данных его нет (как во всех BSL-tools).
            // Пересортировка идёт порциями по `RERANK_POOL` строк, поэтому порядок не
            // зависит от того, какую страницу просят.
            let offset = crate::tools::offset_arg(&args);
            let need = i64::try_from(offset).unwrap_or(i64::MAX / 4) + limit + 1;
            let pool = if words.is_empty() {
                need
            } else {
                (need / RERANK_POOL + 1) * RERANK_POOL
            };
            let rows_iter = stmt.query_map(params!["default", &fts_query, pool], |r| {
                let proc_key: String = r.get(0)?;
                let terms: Option<String> = r.get(1)?;
                Ok((
                    relevance(&words, &proc_key, terms.as_deref().unwrap_or("")),
                    json!({
                        "proc_key": proc_key,
                        "terms": terms,
                        "signature": r.get::<_, Option<String>>(2)?,
                        "score": r.get::<_, f64>(3)?,
                    }),
                ))
            });

            // Типичная причина — невалидный FTS5 синтаксис в query. Возвращаем
            // структурированную ошибку, чтобы LLM подкорректировала запрос.
            let rejected = |e: rusqlite::Error| {
                crate::tools::wrap_error(json!({
                    "error": format!("FTS-запрос '{}' отвергнут: {}", query, e)
                }))
            };
            let rows_iter = match rows_iter {
                Ok(iter) => iter,
                Err(e) => return rejected(e),
            };
            // Нечитаемые строки считаем, а не выбрасываем молча: иначе неполная
            // выдача неотличима от честного «столько и нашлось».
            let mut rows_unreadable: usize = 0;
            let mut found: Vec<(Relevance, Value)> = Vec::new();
            for row in rows_iter {
                match row {
                    Ok(v) => found.push(v),
                    // Синтаксис запроса FTS5 разбирает при чтении первой строки:
                    // не выполнился сам запрос, а не испорчена строка.
                    Err(e @ rusqlite::Error::SqliteFailure(..))
                        if found.is_empty() && rows_unreadable == 0 =>
                    {
                        return rejected(e);
                    }
                    Err(e) => {
                        tracing::warn!("search_terms: строка результата не прочитана: {}", e);
                        rows_unreadable += 1;
                    }
                }
            }

            // Сортировка устойчивая: при равенстве остаётся порядок BM25.
            for portion in found.chunks_mut(RERANK_POOL as usize) {
                portion.sort_by_key(|(relevance, _)| *relevance);
            }
            let page = page::PageInfo::open(
                offset,
                found.len().saturating_sub(offset).min(limit as usize),
                found.len() > offset.saturating_add(limit as usize),
            );
            let truncated = page.has_more;
            let rows: Vec<Value> = found
                .into_iter()
                .skip(offset)
                .take(limit as usize)
                .map(|(_, row)| row)
                .collect();

            // fts_query показываем для прозрачности: агент видит, как его
            // запрос был переписан (OR-семантика), и может скорректироваться.
            let no_results = rows.is_empty();
            let mut result = json!({ "query": query, "fts_query": fts_query, "results": rows });
            if let Some(result) = result.as_object_mut() {
                page.put(result);
            }
            if truncated {
                result["truncated"] = json!(true);
                result["limit"] = json!(limit);
            }
            if rows_unreadable > 0 {
                result["rows_unreadable"] = json!(rows_unreadable);
                result["rows_unreadable_hint"] = json!(format!(
                    "{} строк(и) результата не прочитано — выдача НЕПОЛНАЯ. \
                     Проверьте объект другим инструментом (grep_body/search_function).",
                    rows_unreadable
                ));
            }
            if no_results {
                let hint =
                    match storage.has_indexed_files() {
                        Ok(false) => code_index_core::mcp::tools::HINT_EMPTY_INDEX,
                        Ok(true)
                            if matches!(conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM procedure_enrichment WHERE repo = ?1)",
                        params!["default"],
                        |r| r.get::<_, bool>(0),
                    ), Ok(false)) =>
                        {
                            "Таблица термов пуста — репо ещё не переиндексировано версией с \
                         механическим обогащением (0.30.0+). Нужна полная переиндексация \
                         (`bsl-indexer index <path> --force`); до неё используйте \
                         grep_body/grep_code/search_function/get_function."
                        }
                        _ => {
                            "0 совпадений. Триграммный поиск: запрос должен быть ≥3 символов; \
                         слово ищется подстрокой, поэтому дайте его основу ('отправ' вместо \
                         'отправка'), синоним понятия или OR-комбинацию. Точное имя \
                         символа → find_symbol/get_function."
                        }
                    };
                result["hint"] = json!(hint);
            }
            crate::tools::wrap_with_meta("search_terms", result, Vec::new())
        })
    }
}
