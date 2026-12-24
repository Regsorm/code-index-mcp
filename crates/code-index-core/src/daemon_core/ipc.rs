// IPC-контракт между демоном и его клиентами (MCP-сервер, CLI-команды управления).
//
// Транспорт — HTTP на loopback, тело — JSON. Все структуры сериализуемы и
// десериализуемы через serde, так что сервер и клиент используют одни и те же типы.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub use super::updates::UpdateStatus;

// ── Runtime-info, записываемый демоном при старте ────────────────────────────

/// Содержимое файла `daemon.json` — MCP-клиент читает его, чтобы подключиться к демону.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeInfo {
    /// PID процесса демона.
    pub pid: u32,
    /// Версия демона (CARGO_PKG_VERSION).
    pub version: String,
    /// Фактический хост HTTP-сервера.
    pub http_host: String,
    /// Фактический порт HTTP-сервера (после возможного автовыбора).
    pub http_port: u16,
    /// Время старта в формате RFC 3339.
    pub started_at: String,
}

impl RuntimeInfo {
    /// Базовый URL для HTTP-запросов клиента.
    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.http_host, self.http_port)
    }
}

// ── Ответ GET /health ────────────────────────────────────────────────────────

/// Ответ корневого health-эндпоинта демона.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    /// Общий статус демона. Всегда `"running"` пока HTTP-сервер отвечает.
    pub status: String,
    /// Версия бинарника.
    pub version: String,
    /// PID процесса.
    pub pid: u32,
    /// Сколько секунд демон работает с момента старта.
    pub uptime_sec: u64,
    /// Время старта (RFC 3339).
    pub started_at: String,
    /// Per-папка статусы.
    pub paths: Vec<PathHealth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<UpdateStatus>,
}

/// Статус одной отслеживаемой папки в ответе health.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathHealth {
    /// Абсолютный путь папки (как указан в конфиге, приведённый к канонической форме).
    pub path: PathBuf,
    /// Текущий статус.
    pub status: PathStatus,
    /// Прогресс индексации — `Some` только для `InitialIndexing` и `ReindexingBatch`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    /// Краткое сообщение об ошибке — `Some` только для `Error`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Когда папка последний раз приходила в статус `Ready` (RFC 3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_ready_at: Option<String>,
    /// Файлы, прочитать которые не удалось: в индексе их прежняя версия.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread_files: Option<UnreadFiles>,
}

/// Непрочитанные файлы папки: заняты другим процессом или закрыты правами
/// (issue #195). Демон продолжает их перечитывать.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreadFiles {
    /// Сколько их всего.
    pub count: usize,
    /// Первые `UNREAD_NAMES_MAX` путей относительно корня папки, по алфавиту.
    pub paths: Vec<String>,
}

/// Сколько непрочитанных файлов называть поимённо: статус папки запрашивается
/// на каждый вызов инструмента.
pub const UNREAD_NAMES_MAX: usize = 20;

/// Жизненный цикл отдельной папки, зафиксированный в брифе.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathStatus {
    /// Папки нет в конфиге демона либо демон её ещё не заметил.
    NotStarted,
    /// Идёт первичная индексация (пустая БД либо `.code-index/` отсутствовал).
    InitialIndexing,
    /// Индекс актуален, watcher активен.
    Ready,
    /// Watcher обрабатывает батч изменений файлов.
    ReindexingBatch,
    /// Ядро пачки зафиксировано и видно читателям, досчитывается надстройка
    /// языка (граф вызовов, связи с метаданными).
    ReindexingExtras,
    /// Ошибка — детали в поле `error`.
    Error,
}

/// Прогресс индексации папки.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Progress {
    pub files_done: usize,
    pub files_total: usize,
    /// Процент, округлённый до одного знака. `None` если `files_total == 0`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<f32>,
}

impl Progress {
    pub fn new(done: usize, total: usize) -> Self {
        let percent = if total == 0 {
            None
        } else {
            Some(((done as f32) / (total as f32) * 100.0 * 10.0).round() / 10.0)
        };
        Self {
            files_done: done,
            files_total: total,
            percent,
        }
    }
}

// ── GET /path-status?path=... — оптимизированный эндпоинт для MCP ────────────

/// Ответ `GET /path-status?path=...`. MCP дёргает его при каждом tool-call,
/// чтобы не тащить полный health со всеми папками.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathStatusResponse {
    pub path: PathBuf,
    pub status: PathStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Файлы, прочитать которые не удалось: в индексе их прежняя версия.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread_files: Option<UnreadFiles>,
}

// ── POST /reload ─────────────────────────────────────────────────────────────

/// Ответ `POST /reload`: диагностика — какие папки добавились/убрались.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReloadResponse {
    pub reloaded: bool,
    /// Пути, которых не было до reload.
    pub added: Vec<PathBuf>,
    /// Пути, которые были но убраны из конфига.
    pub removed: Vec<PathBuf>,
    /// Пути, которые отслеживались и остались в конфигурации.
    pub unchanged: Vec<PathBuf>,
    /// Из них те, чей `.code-index/config.json` изменился: обход запускается
    /// заново с новыми настройками.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restarted: Vec<PathBuf>,
    /// Что нужно сделать снаружи, чтобы правка заработала. Пусто — ничего.
    ///
    /// Для применения настроек работающих worker'ов нужен перезапуск демона.
    /// Список путей демон применяет сам, но `serve` держит СВОЙ снимок
    /// "алиас → база", снятый при старте: в режиме `--path` путь, добавленный
    /// в daemon.toml, инструментам не виден, и они отвечают `unknown_repo`
    /// (issue #23). Честный ответ важнее молчания.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restart_required: Vec<String>,
    /// Сообщение об ошибке чтения конфига, если reload провалился.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ── POST /stop ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StopResponse {
    pub stopping: bool,
}

// ── Универсальный JSON-ответ инструмента MCP, когда папка не `Ready` ─────────

/// Структура, которую MCP-tool возвращает клиенту вместо «нормального» результата,
/// когда индекс ещё не готов или демон недоступен. Клиенту (агенту) остаётся
/// распознать поле `status` и поступить соответственно: подождать, запустить
/// демон, добавить путь в конфиг.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ToolUnavailable {
    /// Первичная или массовая переиндексация в процессе.
    Indexing { progress: Progress, message: String },
    /// Запрошенная папка не в конфиге демона.
    NotStarted { message: String },
    /// Алиаса репозитория не существует — опечатка в имени.
    /// Отдельный статус, потому что ждать и повторять запрос бессмысленно
    /// (в отличие от `NotStarted`/`Indexing`, где ожидание уместно).
    UnknownRepo { message: String },
    /// Демон не отвечает на health-IPC.
    DaemonOffline { message: String },
    /// Ошибка на стороне демона — прокинута в поле message.
    Error { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_percent_rounded_to_one_decimal() {
        let p = Progress::new(1, 3);
        assert_eq!(p.files_done, 1);
        assert_eq!(p.files_total, 3);
        assert_eq!(p.percent, Some(33.3));
    }

    #[test]
    fn progress_percent_none_when_total_zero() {
        let p = Progress::new(0, 0);
        assert_eq!(p.percent, None);
    }

    /// «Такого репо нет» и «репо есть, но обход не начинался» — разные ситуации:
    /// в первой ждать бессмысленно, во второй уместно. Значит и машинный
    /// признак `status` у них обязан различаться.
    #[test]
    fn unknown_repo_status_differs_from_not_started() {
        let unknown = serde_json::to_string(&ToolUnavailable::UnknownRepo {
            message: "Неизвестный repo 'нетТакого'".to_string(),
        })
        .unwrap();
        let not_started = serde_json::to_string(&ToolUnavailable::NotStarted {
            message: "Путь не отслеживается демоном".to_string(),
        })
        .unwrap();

        assert!(
            unknown.contains("\"status\":\"unknown_repo\""),
            "{}",
            unknown
        );
        assert!(
            not_started.contains("\"status\":\"not_started\""),
            "{}",
            not_started
        );
    }

    #[test]
    fn path_status_serializes_as_snake_case() {
        let s = serde_json::to_string(&PathStatus::InitialIndexing).unwrap();
        assert_eq!(s, "\"initial_indexing\"");
    }

    #[test]
    fn path_status_reindexing_extras_serializes_as_snake_case() {
        let s = serde_json::to_string(&PathStatus::ReindexingExtras).unwrap();
        assert_eq!(s, "\"reindexing_extras\"");
        let back: PathStatus = serde_json::from_str("\"reindexing_extras\"").unwrap();
        assert_eq!(back, PathStatus::ReindexingExtras);
    }

    #[test]
    fn tool_unavailable_tag_on_status_field() {
        let t = ToolUnavailable::DaemonOffline {
            message: "offline".into(),
        };
        let s = serde_json::to_string(&t).unwrap();
        assert!(s.contains("\"status\":\"daemon_offline\""));
        assert!(s.contains("\"message\":\"offline\""));
    }
}
