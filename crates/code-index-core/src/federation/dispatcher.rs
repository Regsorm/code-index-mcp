// Диспатч remote tool-call — обёртка над `RemoteClientPool::get_or_create`
// и `RemoteServeClient::call_federated` с единым форматом ошибок.
//
// На failure возвращаем JSON-string с `status: "federation_error"` —
// клиент MCP-протокола получит её как обычный tool-result, без RPC-ошибки.

use serde::Serialize;
use serde_json::Value;

use super::client::{CallFailure, NodeState, RemoteClientPool};

/// Сериализовать `params` (наша `*Params` структура) в JSON и форвардить
/// удалённому serve. Возвращает строку — успех (тот же ответ, что вернул бы
/// удалённый tool-handler) либо federation-error JSON.
///
/// `port` — per-host порт удалённого serve. Берётся из `RepoEntry::port`,
/// который в свою очередь из `ServePathEntry::effective_port()` в `serve.toml`.
pub async fn dispatch_remote<P: Serialize>(
    pool: &RemoteClientPool,
    ip: &str,
    port: u16,
    tool: &str,
    params: &P,
) -> String {
    let params_json = match serde_json::to_value(params) {
        Ok(v) => v,
        Err(e) => return federation_error(tool, ip, format!("Сериализация params: {}", e)),
    };
    dispatch_remote_value(pool, ip, port, tool, params_json).await
}

/// То же что `dispatch_remote`, но `params` — уже готовый `serde_json::Value`.
/// Используется приёмной стороной в `get_stats(repo=Some)` для проброса.
pub async fn dispatch_remote_value(
    pool: &RemoteClientPool,
    ip: &str,
    port: u16,
    tool: &str,
    params: Value,
) -> String {
    let client = match pool.get_or_create(ip, port).await {
        Ok(c) => c,
        Err(e) => return federation_error(tool, ip, format!("Не удалось создать клиент: {}", e)),
    };
    match client.call_federated(tool, &params).await {
        Ok(body) => body,
        Err(e) => explain(tool, ip, &params, client.timeout(), e),
    }
}

/// Отказ с причиной: `timeout` — узел работает, но не успел; `not_responding` —
/// соединение есть, ответа нет; `unreachable` — соединения нет.
fn explain(
    tool: &str,
    ip: &str,
    params: &Value,
    timeout: std::time::Duration,
    failure: CallFailure,
) -> String {
    let body = federation_error(tool, ip, failure.message);
    let Some(node) = failure.node else {
        return body;
    };
    // Инструменты расширения идут одним маршрутом, имя лежит в параметрах.
    let name = params.get("tool_name").and_then(Value::as_str);
    let (reason, hint) = advice(node, name.unwrap_or(tool), timeout);
    let Ok(mut value) = serde_json::from_str::<Value>(&body) else {
        return body;
    };
    value["reason"] = reason.into();
    value["hint"] = hint.into();
    value.to_string()
}

/// Причина отказа и совет по состоянию узла.
pub(crate) fn advice(
    node: NodeState,
    tool: &str,
    timeout: std::time::Duration,
) -> (&'static str, String) {
    let narrower = narrower(tool);
    match node {
        NodeState::Answers => {
            let hint = format!(
                "Узел работает, но запрос не уложился в {} с. Тот же запрос, скорее всего, снова не успеет: {}.",
                (timeout.as_secs_f32() * 10.0).round() / 10.0,
                narrower
            );
            ("timeout", hint)
        }
        NodeState::Silent => (
            "not_responding",
            // Узлы до 1.29.0 молчат и тогда, когда просто заняты тяжёлым запросом.
            format!(
                "Узел принимает соединение, но не отвечает и на проверочный запрос: завис либо занят \
                 тяжёлым запросом, возможно этим же. Сузьте запрос: {narrower}. Если не проходит и \
                 простой запрос, проверьте службу serve на этом узле."
            ),
        ),
        NodeState::Unreachable => (
            "unreachable",
            "Соединение с узлом не устанавливается: serve не запущен, узел выключен либо в serve.toml \
             неверный адрес или порт."
                .to_string(),
        ),
    }
}

/// Чем сузить запрос или каким инструментом его заменить.
fn narrower(tool: &str) -> &'static str {
    match tool {
        "search_function" | "search_class" => {
            "задайте или сузьте `path_glob` и `language`, а при известном имени возьмите `find_symbol`"
        }
        "search_text" | "grep_body" | "grep_code" | "grep_text" | "find_symbol"
        | "get_function" | "get_class" | "get_callees" => {
            "задайте или сузьте `path_glob` и `language`"
        }
        "get_callers" => "задайте или сузьте `path_glob` и `callee_path_glob`",
        "list_files" => "задайте или сузьте `path_prefix` и `path_glob`",
        "query_call_sites" => {
            "укажите вызывающую процедуру в `caller` либо возьмите `get_callers` с `path_glob`"
        }
        "get_call_tree" => "уменьшите `depth` и `max_nodes`",
        "find_path" | "find_path_bsl" | "find_data_path" => "уменьшите `max_depth`",
        "get_data_links" | "posting_map" => "уменьшите `depth`",
        "find_references" => "запросите один раздел через `section`",
        "get_object_profile" | "get_object_structure" => "запросите нужные разделы через `sections`",
        "git_changed_files" => "сократите промежуток `from`–`to` или сузьте `path_glob`",
        "git_changed_functions" => {
            "сократите промежуток `from`–`to`, сузьте `path_glob` либо возьмите `git_changed_files`, \
             а затем `git_diff` по нужному файлу"
        }
        "git_changes_by_object" => {
            "сократите промежуток `from`–`to` либо возьмите `git_changed_files` с `path_glob`"
        }
        "git_diff" => "сократите промежуток `from`–`to`",
        "git_log" => "укажите файл или папку в `path`",
        "bsl_sql" => "добавьте в запрос условие отбора и `LIMIT` или разбейте его на части",
        _ => "уточните имя или путь в параметрах",
    }
}

/// Стандартная JSON-обёртка для federation-error.
pub fn federation_error(tool: &str, ip: &str, message: impl Into<String>) -> String {
    let v = serde_json::json!({
        "status": "federation_error",
        "tool": tool,
        "ip": ip,
        "message": message.into(),
    });
    serde_json::to_string(&v)
        .unwrap_or_else(|_| format!("{{\"status\":\"federation_error\",\"tool\":\"{}\"}}", tool))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn unreachable_remote_returns_federation_error_json() {
        // Порт 1 на 127.0.0.1 — connect быстро упадёт с RST.
        let pool = super::super::client::RemoteClientPool::new(Duration::from_millis(500));
        let body = dispatch_remote(
            &pool,
            "127.0.0.1",
            1,
            "search_function",
            &serde_json::json!({"repo": "x", "query": "y"}),
        )
        .await;
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["status"], "federation_error");
        assert_eq!(parsed["tool"], "search_function");
        assert_eq!(parsed["ip"], "127.0.0.1");
        assert!(!parsed["message"].as_str().unwrap().is_empty());
        assert_eq!(parsed["reason"], "unreachable");
    }

    async fn ask(port: u16, tool: &str, params: Value) -> Value {
        let pool = super::super::client::RemoteClientPool::new(Duration::from_millis(300));
        let body = dispatch_remote_value(&pool, "127.0.0.1", port, tool, params).await;
        serde_json::from_str(&body).unwrap()
    }

    /// Узел жив, но считает дольше предела. Проверочного пути у него нет, как и у
    /// прежних версий: ответа 404 достаточно.
    #[tokio::test]
    async fn slow_answer_of_a_live_node_is_a_timeout_with_advice() {
        let slow = || async {
            tokio::time::sleep(Duration::from_secs(20)).await;
            "{}"
        };
        let router = axum::Router::new()
            .route("/federate/extension", axum::routing::post(slow))
            .route("/federate/grep_body", axum::routing::post(slow));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, router).await });

        let answer = ask(port, "grep_body", serde_json::json!({"repo": "x"})).await;
        assert_eq!(answer["status"], "federation_error");
        assert_eq!(answer["reason"], "timeout");
        assert!(answer["hint"].as_str().unwrap().contains("path_glob"));

        let params = serde_json::json!({"tool_name": "query_call_sites", "args": {"repo": "x"}});
        let answer = ask(port, "extension", params).await;
        assert_eq!(answer["reason"], "timeout");
        assert!(answer["hint"].as_str().unwrap().contains("caller"));
    }

    /// Соединение принимает система, а сам процесс не отвечает.
    #[tokio::test]
    async fn hung_node_is_not_responding() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let answer = ask(port, "grep_body", serde_json::json!({"repo": "x"})).await;
        assert_eq!(answer["status"], "federation_error");
        assert_eq!(answer["reason"], "not_responding");
    }

    /// Узел ответил ошибкой: причина уже в `message`, гадать не о чем.
    #[tokio::test]
    async fn error_status_has_no_reason() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, axum::Router::new()).await });
        let answer = ask(port, "grep_body", serde_json::json!({"repo": "x"})).await;
        assert!(answer["message"].as_str().unwrap().contains("404"));
        assert!(answer.get("reason").is_none());
    }
}
