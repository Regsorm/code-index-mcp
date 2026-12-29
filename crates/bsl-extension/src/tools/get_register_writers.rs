// MCP-tool `get_register_writers` — регистраторы регистра и движения документа.
//
// Отвечает сразу на два встречных вопроса по recorder-рёбрам таблицы
// `data_links` (link_kind = "recorder", документ → регистр):
//   * «какие документы пишут движения в регистр R» (object = регистр) →
//     поле `writers`;
//   * «в какие регистры пишет документ D» (object = документ) →
//     поле `writes_to`.
//
// Источник рёбер — декларативный состав `<RegisterRecords>` в XML каждого
// документа (а не разбор кода проведения) — это точный список регистраторов
// из метаданных, без ложных срабатываний.
//
// Закрывает пробел, из-за которого `get_data_links(register, direction=in)`
// не показывал движения: тот граф моделирует ссылочные реквизиты, а
// «документ пишет в регистр» — отдельный вид связи. Здесь он целевой и
// не тонет среди ссылочных рёбер.
//
// Защита контекста: каждая сторона ограничена `CAP` именами (возвращаются
// только имена объектов, поэтому потолок высокий — страховка от
// патологически связанных объектов). При обрезке — `writers_truncated` /
// `writes_to_truncated`.

use std::future::Future;
use std::pin::Pin;

use code_index_core::extension::{CatalogEntry, IndexTool, ToolContext};
use code_index_core::mcp::page::PageInfo;
use rusqlite::params;
use serde_json::{json, Value};

/// Потолок имён на сторону (writers/writes_to). Возвращаются только имена
/// объектов — поэтому высокий; защита от патологических случаев.
const CAP: i64 = 500;

pub struct GetRegisterWritersTool;

impl IndexTool for GetRegisterWritersTool {
    fn name(&self) -> &str {
        "get_register_writers"
    }

    fn description(&self) -> &str {
        "Регистраторы регистра и движения документа 1С по recorder-рёбрам \
         (составу движений из метаданных). Для регистра (например \
         'AccumulationRegister.ТоварыНаСкладах') возвращает в 'writers' список \
         документов, пишущих в него движения. Для документа (например \
         'Document.РеализацияТоваровУслуг') возвращает в 'writes_to' список \
         регистров, в которые он пишет. Один вызов закрывает оба направления — \
         тип объекта определять заранее не нужно. Точнее разбора кода проведения \
         (источник — декларативный состав движений документа). Каждая сторона \
         ограничена 500 именами (при обрезке — writers_truncated/writes_to_truncated). \
         found показывает наличие имени в перечне метаданных. При отсутствии \
         имени и движений похожие имена приводятся в did_you_mean. \
         For BSL/1C repositories only."
    }

    fn catalog_entry(&self) -> Option<CatalogEntry> {
        Some(CatalogEntry {
            group: "metadata",
            summary: "Регистраторы регистра или движения документа",
            example: json!({"object": "AccumulationRegister.Stock"}),
        })
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Алиас репозитория" },
                "object": {
                    "type": "string",
                    "description": "Канонический объект: регистр ('AccumulationRegister.ТоварыНаСкладах', 'InformationRegister.Цены', 'AccountingRegister.Хозрасчетный') или документ ('Document.РеализацияТоваровУслуг')"
                },
                "offset": crate::tools::offset_schema()
            },
            "required": ["repo", "object"]
        })
    }

    fn adopt_object_name(&self, args: &mut serde_json::Map<String, Value>) {
        crate::tools::adopt_object_name(self, "object", args);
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
            let object = match crate::tools::object_value(&args, "object") {
                Some(s) => crate::code_usages::normalize_object_ref(s).into_owned(),
                None => {
                    return crate::tools::wrap_error(json!({
                        "error": "missing required parameter 'object' (string)"
                    }));
                }
            };

            let storage = match ctx.storage.get().await {
                Ok(s) => s,
                Err(e) => {
                    return crate::tools::wrap_error(serde_json::json!({
                        "error": format!("storage pool: {}", e)
                    }));
                }
            };
            let conn = storage.conn();

            // Имя приводим к записи из конфигурации: иначе иной регистр кириллицы
            // давал `writers: []` — «у регистра нет ни одного регистратора».
            let (object, found) = crate::tools::resolve_object(conn, &object);

            // Смещение действует в каждой стороне отдельно, как и потолок имён.
            let offset = crate::tools::offset_arg(&args);

            // writers — кто пишет в этот объект как в регистр (to_object = object).
            let recorders = |side| query_recorders(conn, &object, side, offset);
            let (writers, writers_truncated) = match recorders(Side::Writers) {
                Ok(v) => v,
                Err(e) => {
                    return crate::tools::wrap_error(json!({
                        "error": format!("database error (writers): {}", e)
                    }))
                }
            };
            // writes_to — в какие регистры пишет этот объект как документ
            // (from_object = object).
            let (writes_to, writes_to_truncated) = match recorders(Side::WritesTo) {
                Ok(v) => v,
                Err(e) => {
                    return crate::tools::wrap_error(json!({
                        "error": format!("database error (writes_to): {}", e)
                    }))
                }
            };

            // Готовые счётчики (детерминированно): модель цитирует число, а не
            // пересчитывает массив — LLM занижает длину длинных списков (43→40).
            // Считаем ДО перемещения векторов в json!.
            let count_by_type = |v: &[String]| -> serde_json::Map<String, Value> {
                let mut m: std::collections::BTreeMap<String, usize> =
                    std::collections::BTreeMap::new();
                for name in v {
                    let t = name.split('.').next().unwrap_or("").to_string();
                    *m.entry(t).or_insert(0) += 1;
                }
                m.into_iter().map(|(k, c)| (k, json!(c))).collect()
            };
            let writers_count = writers.len();
            let writes_to_count = writes_to.len();
            let writers_by_type = count_by_type(&writers);
            let writes_to_by_type = count_by_type(&writes_to);

            let mut result = json!({
                "object": object,
                "writers": writers,
                "writers_count": writers_count,
                "writers_count_by_type": writers_by_type,
                "writers_truncated": writers_truncated,
                "writes_to": writes_to,
                "writes_to_count": writes_to_count,
                "writes_to_count_by_type": writes_to_by_type,
                "writes_to_truncated": writes_to_truncated,
            });
            let page = PageInfo::open(
                offset,
                writers_count.max(writes_to_count),
                writers_truncated || writes_to_truncated,
            );
            if let Some(result) = result.as_object_mut() {
                page.put(result);
            }
            // Пустые списки у объекта, которого нет в перечне, — не «движений
            // нет», а неверное имя: отличаем одно от другого.
            let empty = writers_count == 0 && writes_to_count == 0 && offset == 0;
            if let Some(hint) =
                crate::tools::mark_object_found(conn, &mut result, &object, found, empty)
            {
                result["hint"] = json!(hint);
            }
            crate::tools::wrap_with_meta("get_register_writers", result, Vec::new())
        })
    }
}

/// Сторона запроса по recorder-рёбрам.
enum Side {
    /// Документы, пишущие в `object` (object стоит как to_object — регистр).
    Writers,
    /// Регистры, в которые пишет `object` (object стоит как from_object — документ).
    WritesTo,
}

/// Выбрать встречную сторону recorder-рёбер для объекта, не более CAP штук.
/// Writers  → from_object WHERE to_object = object.
/// WritesTo → to_object   WHERE from_object = object.
/// Возвращает (имена, truncated).
fn query_recorders(
    conn: &rusqlite::Connection,
    object: &str,
    side: Side,
    offset: usize,
) -> rusqlite::Result<(Vec<String>, bool)> {
    let sql = match side {
        Side::Writers => {
            "SELECT DISTINCT from_object FROM data_links \
             WHERE repo = ?1 AND link_kind = 'recorder' AND to_object = ?2 \
             ORDER BY from_object LIMIT ?3 OFFSET ?4"
        }
        Side::WritesTo => {
            "SELECT DISTINCT to_object FROM data_links \
             WHERE repo = ?1 AND link_kind = 'recorder' AND from_object = ?2 \
             ORDER BY to_object LIMIT ?3 OFFSET ?4"
        }
    };
    let mut stmt = conn.prepare(sql)?;
    // CAP+1 — чтобы отличить «ровно CAP» от «есть ещё».
    let rows = stmt.query_map(params!["default", object, CAP + 1, offset as i64], |r| {
        r.get::<_, String>(0)
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    let truncated = out.len() as i64 > CAP;
    if truncated {
        out.truncate(CAP as usize);
    }
    Ok((out, truncated))
}
