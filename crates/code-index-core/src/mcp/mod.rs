// MCP-сервер (v0.5+) — тонкий read-only слой над SQLite-индексом.
//
// Multi-repo: один stdio-процесс держит открытыми несколько SQLite-баз
// (по одной на репозиторий), диспатч по параметру `repo` в каждом tool-call.
// Перед каждым tool-call проверяет у демона статус папки для конкретного репо.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::{ArcSwap, ArcSwapOption};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, CustomRequest,
        CustomResult, ErrorCode, Implementation, ListToolsResult, PaginatedRequestParams,
        ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
    },
    service::{NotificationContext, Peer, RequestContext},
    tool, tool_router, ErrorData, RoleServer, ServerHandler,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::extension::{IndexTool, LanguageProcessor, ProcessorRegistry};
use crate::federation::client::RemoteClientPool;
use crate::federation::repos::FederatedRepo;
use crate::serve_cache::ServeCache;
use crate::serve_dedup::SessionDedup;
use crate::storage::{PoolConfig, Storage, StoragePool};

mod args;
pub mod cap;
pub mod config_watch;
pub mod git_tools;
pub mod multi_repo;
pub mod page;
pub mod tools;
pub(crate) mod update_notice;

/// Настройки git-слоя одной локальной записи репозитория.
///
/// Приходят из `daemon.toml` (`[[paths]].git` / `[[paths]].git_path`) и
/// применяются к записи атомарно при загрузке конфигурации и на каждое
/// перечитывание. Включение эффективно только при `enabled == true`
/// (`git = true` в TOML); отсутствие настройки, `git = false` и удаление
/// `git_path` возвращают узел в выключенное состояние.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoGitConfig {
    /// Git-слой включён для этого репозитория.
    pub enabled: bool,
    /// Настроенный путь к git-репозиторию; `None` — брать `PathEntry.path`.
    /// Заполняется только вместе с `enabled`.
    pub git_path: Option<PathBuf>,
}

/// IP по умолчанию для legacy-конструкторов (моно-режим без serve.toml).
/// Все репо считаются local на этом IP.
pub(crate) const LEGACY_OWN_IP: &str = "127.0.0.1";

// ── Один репозиторий, обслуживаемый сервером ───────────────────────────────

/// Одна запись в репо-карте.
///
/// Для local-репо заполнены `root_path` и `storage` — tool-handler читает
/// данные из локального SQLite. Для remote — оба поля `None`, `is_local=false`,
/// и tool-handler форвардит запрос через `RemoteClientPool` по `ip`.
#[derive(Clone)]
pub struct RepoEntry {
    /// Канонический путь к корню проекта (только для local).
    pub root_path: Option<PathBuf>,
    /// Пул read-only SQLite-соединений (только для local). Несколько соединений
    /// позволяют читать индекс одновременно — запросы к одному репо больше не
    /// сериализуются на едином мьютексе. БД read-only, на запись не конкурирует.
    pub storage: Option<Arc<StoragePool>>,
    /// IP машины, на которой лежит репо (для решения local vs remote и логов).
    pub ip: String,
    /// Порт удалённого `code-index serve` для federate-форвардинга.
    /// Для remote-репо — обязателен (default `DEFAULT_REMOTE_PORT` из
    /// `serve.toml::ServePathEntry::effective_port`). Для local-репо —
    /// заполнен тем же значением, что и у remote (информационно), но не
    /// используется: tool-handler идёт по local-ветке.
    pub port: u16,
    /// `true` если репо обслуживается этим процессом (`ip == own_ip`).
    pub is_local: bool,
    /// Преобладающий язык, под который репо классифицирован. Определяется
    /// при загрузке конфига (явно из TOML или auto-detect). `None` — пока
    /// не определён (например, для remote-репо без локального daemon.toml).
    /// Используется для conditional registration MCP-tools и для
    /// валидации совместимости в `IndexTool::execute`.
    pub language: Option<String>,
    /// Процессор языка этого репо (из `ProcessorRegistry` по `language`).
    /// Нужен tool-слою, чтобы спросить у расширения декларативные привязки
    /// (`LanguageProcessor::declarative_callers`). `None` — remote-репо,
    /// язык не определён либо сервер собран без реестра.
    pub processor: Option<Arc<dyn LanguageProcessor>>,
    /// Настройки git-слоя (только для local-записей). Legacy-конструкторы
    /// без конфигурации оставляют git выключенным.
    pub git_config: RepoGitConfig,
}

impl RepoEntry {
    /// Ссылка на корневой путь — для local. Panic для remote (ловит баги
    /// диспатчера: tools::* не должны вызываться для remote).
    pub fn local_root(&self) -> &Path {
        self.root_path.as_ref().unwrap_or_else(|| {
            panic!(
                "local_root() вызван для remote-репо ip={} — это баг диспатчера",
                self.ip
            )
        })
    }

    /// Ссылка на пул соединений — для local. Panic для remote.
    pub fn storage_pool(&self) -> &Arc<StoragePool> {
        self.storage.as_ref().unwrap_or_else(|| {
            panic!(
                "storage_pool() вызван для remote-репо ip={} — это баг диспатчера",
                self.ip
            )
        })
    }
}

// ── Параметры инструментов ─────────────────────────────────────────────────
//
// Везде добавлен `repo: String` — алиас репозитория, выбранный при старте сервера
// (см. `code-index serve --path <alias>=<dir>`). Если передан неизвестный alias —
// возвращается ToolUnavailable::NotStarted.

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    pub query: String,
    pub limit: Option<usize>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    pub language: Option<String>,
    /// Glob по path для сужения поиска (Phase 1, post-filter в MCP-слое).
    /// Например `src/**/*.py` или `Documents/**`.
    pub path_glob: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct NameParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    /// Точное имя символа. Запасные имена на входе (модели путают ключ):
    /// `symbol`, `query` принимаются как `name` — иначе слепой вызов падал
    /// с тёмной ошибкой разборщика «missing field name» (потерянный ход).
    #[serde(alias = "symbol", alias = "query")]
    pub name: String,
    pub language: Option<String>,
    /// Glob по path (Phase 1, post-filter).
    pub path_glob: Option<String>,
    /// Синоним `path_glob`: имя ключа переносится из встроенных инструментов
    /// чтения (`path`), и раньше он отбрасывался — отбор по файлу не срабатывал,
    /// а ответ выглядел исправным (issue #23).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Сколько записей каждого вида вернуть (default 50, предел 500).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

/// Параметры для get_function/get_class с поддержкой МАССОВОГО режима:
/// одиночное `name` ИЛИ список `names` (структуры нескольких символов одним
/// вызовом → {results:[...]}). find_symbol на это не переводим — у него свой
/// одиночный NameParams.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct MultiNameParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    /// Имя ОДНОГО символа. Для нескольких — `names`.
    pub name: Option<String>,
    /// Список имён для МАССОВОГО запроса. Применяй ТОЛЬКО когда заведомо нужны все из набора (см. описание инструмента); отбираешь релевантные — по одному 'name'.
    /// Ответ — {results:[...]} в порядке запроса. Передавайте либо `name`, либо `names`.
    pub names: Option<Vec<String>>,
    pub language: Option<String>,
    /// Glob по path (Phase 1, post-filter).
    pub path_glob: Option<String>,
    /// Синоним `path_glob` — см. `NameParams::path` (issue #23).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

impl NameParams {
    /// Свести синоним `path` в `path_glob` ДО любых отборов и пересылки на
    /// удалённый узел: иначе ключ принимается, но не применяется — ответ
    /// выглядит исправным, а отбор по файлу пропущен (issue #23).
    fn normalize_path_alias(mut self) -> Self {
        if self.path_glob.is_none() {
            self.path_glob = self.path.take();
        }
        self.path = None;
        self
    }
}

impl MultiNameParams {
    /// Синоним `path` → `path_glob` (issue #23), см. [`NameParams`].
    fn normalize_path_alias(mut self) -> Self {
        if self.path_glob.is_none() {
            self.path_glob = self.path.take();
        }
        self.path = None;
        self
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FunctionNameParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    /// Точное имя функции. Запасные ключи на входе (модели путают параметр
    /// с get_function): `name`, `symbol` принимаются как `function_name` —
    /// иначе слепой вызов get_callers/get_callees падал тёмной ошибкой
    /// разборщика «missing field function_name» (потерянный ход).
    #[serde(alias = "name", alias = "symbol")]
    pub function_name: String,
    pub language: Option<String>,
    /// Cap на число рёбер графа вызовов (default 200). При обрезке в ответе —
    /// {truncated, total, limit}. Защищает от мегабайтных ответов на «горячих» функциях.
    pub limit: Option<usize>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    /// Glob по ПУТИ ФАЙЛА-ИСТОЧНИКА вызова (SQL-pushdown). Нужен там, где имя
    /// неоднозначно: у `Dispose`, `RunAsync`, `new` вызовы разных классов
    /// ложатся в один список, а класса (типа приёмника) в ребре графа нет —
    /// отбор по файлу остаётся единственным проверяемым сужением.
    pub path_glob: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CallerParams {
    #[serde(flatten)]
    pub function: FunctionNameParams,
    /// BSL: glob по файлу определения вызываемой процедуры. Только прямые вызовы с адресом в графе.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callee_path_glob: Option<String>,
    /// For form event bindings, include the original name from the indexed Form.xml.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_event_xml: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FindPathParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    /// Имя функции-источника (caller) — начало пути. `путь::имя` — функция этого файла.
    pub from: String,
    /// Имя функции-цели (callee) — конец пути. `путь::имя` — функция этого файла.
    pub to: String,
    /// Максимальная длина пути (число рёбер), [1..10]. По умолчанию 5.
    pub max_depth: Option<i64>,
    /// Опциональный фильтр по языку файла-источника ребра (rust/python/bsl/…).
    pub language: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CallTreeParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    /// Имя функции-корня дерева.
    pub root: String,
    /// Направление: "callees"/"down" (что вызывает root, вглубь — по умолчанию)
    /// или "callers"/"up" (кто вызывает root).
    pub direction: Option<String>,
    /// Глубина дерева (число уровней), [1..10]. По умолчанию 3.
    pub max_depth: Option<i64>,
    /// Алиас для `max_depth`: у соседних инструментов (и в системных промптах)
    /// тот же смысл носит короткое имя `depth`. Ключ принимался молча и не
    /// применялся — обход шёл на дефолтной глубине (issue #22). Если заданы
    /// оба, главнее `max_depth`.
    pub depth: Option<i64>,
    /// Cap на число рёбер, [1..5000]. По умолчанию 200; при обрезке — truncated=true.
    pub max_nodes: Option<i64>,
    /// Опциональный фильтр по языку файла-источника ребра.
    pub language: Option<String>,
    /// Бюджет размера ответа в байтах; по умолчанию — бюджет сервера.
    /// Не уместившиеся дальние рёбра отбрасываются — в ответе truncated,
    /// edges_total, edges_shown и hint.
    pub max_response_bytes: Option<usize>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ImportParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    /// Внутренний номер файла. Инструменты его не показывают — указывай `path`.
    pub file_id: Option<i64>,
    /// Путь файла в индексе: импорты этого файла. Вместе с `module` — только импорты
    /// этого модуля.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Имя модуля, как в import-операторе: все места, где его импортируют.
    pub module: Option<String>,
    pub language: Option<String>,
    /// Cap на число импортов в ответе (default 200). При обрезке — {truncated, total, limit}.
    pub limit: Option<usize>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FilePathParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    pub path: String,
    /// Отдать карту плоским списком items, страницами по размеру ответа. Нужен для
    /// большого модуля: готовый вызов — в `page.next_call`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<bool>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GrepBodyParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    /// Подстрока: ищется буквально, регистр не учитывается (в том числе у
    /// кириллицы). Подстановочных знаков нет — `%` и `_` обычные символы.
    pub pattern: Option<String>,
    /// Регулярное выражение (REGEXP).
    pub regex: Option<String>,
    /// Алиас для `regex` (частая путаница: модели передают `query`).
    /// Если ни `pattern`, ни `regex` не заданы — используется `query` как regex.
    pub query: Option<String>,
    pub language: Option<String>,
    /// Максимум находок в ответе. Default 30. При обрезке — `truncated=true`.
    pub limit: Option<usize>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    /// Glob по path для сужения поиска. SQL-pushdown.
    pub path_glob: Option<String>,
    /// Алиас для `path_glob` — как у `grep_code`/`grep_text`: одно имя не должно
    /// значить в семействе разное (issue #22).
    pub glob: Option<String>,
    /// Сколько строк до/после совпадения возвращать в `context`.
    /// 0 (по умолчанию) — без контекста, как раньше.
    pub context_lines: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct StatsParams {
    /// Алиас репозитория. Если не указан — возвращается статистика по всем подключённым репо.
    pub repo: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct HealthParams {
    #[serde(default)]
    #[schemars(
        description = "Вернуть версию, статус демона и число репозиториев по состояниям без списка алиасов и путей. По умолчанию возвращается полный отчёт."
    )]
    pub brief: bool,
}

// ── Phase 1 параметры (v0.7.0) ──

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct StatFileParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    /// Путь к файлу как он хранится в индексе (см. list_files).
    pub path: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListFilesParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    /// Glob по path (`**/*.py`, `Documents/**/*.bsl`). Опционально.
    pub pattern: Option<String>,
    /// Синоним pattern. Если заданы оба параметра, используется pattern.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
    /// Синоним pattern. Приоритет: pattern, glob, path_glob.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_glob: Option<String>,
    /// Префикс по path (`src/auth/`). Опционально.
    pub path_prefix: Option<String>,
    /// Синоним path_prefix. Если заданы оба параметра, используется path_prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub language: Option<String>,
    /// Максимум файлов в ответе. Default 500. При обрезке в ответе —
    /// {truncated, total, shown, limit}.
    pub limit: Option<usize>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

impl ListFilesParams {
    pub(crate) fn normalize_pattern_alias(mut self) -> Self {
        let glob = self.glob.take();
        let path_glob = self.path_glob.take();
        let path = self.path.take();
        self.pattern = self.pattern.or(glob).or(path_glob);
        self.path_prefix = self.path_prefix.or(path);
        self
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GitLogParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Git-слой должен быть включён: `git = true` в [[paths]] daemon.toml.
    pub repo: String,
    /// Ревизия: хеш, ветка, тег или локальная дата (`YYYY-MM-DD`,
    /// `YYYY-MM-DD HH:MM`, `YYYY-MM-DDTHH:MM`). По умолчанию HEAD.
    pub rev: Option<String>,
    /// Буквальный путь от корня индекса. Ограничивает историю одним файлом
    /// или каталогом.
    pub path: Option<String>,
    /// Максимум коммитов в ответе (default 20). `total` считается по всей
    /// подходящей истории до обрезки.
    pub limit: Option<usize>,
    /// Часовой пояс для дат без смещения: `+03:00` (или `UTC`). Не задан —
    /// локальный пояс исполняющей машины.
    pub tz: Option<String>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GitChangedFilesParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория; git-слой должен быть включён.
    pub repo: String,
    /// Нижняя граница диапазона: ревизия или локальная дата. Без `from`
    /// диапазон пуст (снимок сравнивается сам с собой).
    pub from: Option<String>,
    /// Верхняя граница диапазона: ревизия или локальная дата. По умолчанию HEAD.
    pub to: Option<String>,
    /// Glob по индексному пути, сужающий список изменений.
    pub path_glob: Option<String>,
    /// Максимум файлов в ответе (default 200).
    pub limit: Option<usize>,
    /// Часовой пояс для дат без смещения: `+03:00` (или `UTC`). Не задан —
    /// локальный пояс исполняющей машины.
    pub tz: Option<String>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GitChangedFunctionsParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория; git-слой должен быть включён.
    pub repo: String,
    /// Нижняя граница диапазона: ревизия или локальная дата. Без `from`
    /// диапазон пуст.
    pub from: Option<String>,
    /// Верхняя граница диапазона: ревизия или локальная дата. По умолчанию HEAD.
    pub to: Option<String>,
    /// Glob по индексному пути, сужающий список файлов.
    pub path_glob: Option<String>,
    /// Максимум процедур в ответе (default 100). `functions_total` и
    /// `by_change` считаются до обрезки по разобранным файлам (не больше 300 за вызов,
    /// иначе `files_truncated`; остальные — по `page.next_call`).
    pub limit: Option<usize>,
    /// С какого изменённого файла продолжать, когда их больше 300. Значение берётся из
    /// `page.next_call`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_offset: Option<usize>,
    /// Добавить обход вверх к подтверждённым точкам входа (только 1С).
    pub include_entry_points: Option<bool>,
    /// Глубина обхода к точкам входа (default 3, не больше 6).
    pub max_depth: Option<usize>,
    /// Общий бюджет обхода (default и максимум 500 узлов).
    pub max_nodes: Option<usize>,
    /// Часовой пояс для дат без смещения: `+03:00` (или `UTC`). Не задан —
    /// локальный пояс исполняющей машины.
    pub tz: Option<String>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GitChangesByObjectParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория; git-слой должен быть включён.
    pub repo: String,
    /// Нижняя граница диапазона: ревизия или локальная дата.
    pub from: Option<String>,
    /// Верхняя граница диапазона: ревизия или локальная дата. По умолчанию HEAD.
    pub to: Option<String>,
    /// Максимум объектов в ответе (default 100). `totals` и `objects_total`
    /// всегда полные.
    pub limit: Option<usize>,
    /// Отдавать пути файлов внутри объектов (default false).
    pub include_files: Option<bool>,
    /// Часовой пояс для дат без смещения: `+03:00` (или `UTC`). Не задан —
    /// локальный пояс исполняющей машины.
    pub tz: Option<String>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GitDiffParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория; git-слой должен быть включён.
    pub repo: String,
    /// ОБЯЗАТЕЛЕН. Буквальный путь от корня индекса.
    pub path: String,
    /// Нижняя граница диапазона: ревизия или локальная дата.
    pub from: Option<String>,
    /// Верхняя граница диапазона: ревизия или локальная дата. По умолчанию HEAD.
    pub to: Option<String>,
    /// Контекст unified diff (default 3).
    pub context_lines: Option<usize>,
    /// Предел длины патча в Unicode-символах (default 20000).
    pub max_chars: Option<usize>,
    /// Часовой пояс для дат без смещения: `+03:00` (или `UTC`). Не задан —
    /// локальный пояс исполняющей машины.
    pub tz: Option<String>,
    /// Сколько знаков текста пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GitShowFileParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория; git-слой должен быть включён.
    pub repo: String,
    /// ОБЯЗАТЕЛЕН. Буквальный путь от корня индекса.
    pub path: String,
    /// Ревизия: хеш, ветка, тег или локальная дата. По умолчанию HEAD.
    pub rev: Option<String>,
    /// Начало диапазона строк, 1-based inclusive (default 1).
    pub line_start: Option<usize>,
    /// Конец диапазона строк, 1-based inclusive (default — конец файла).
    pub line_end: Option<usize>,
    /// Предел длины содержимого в Unicode-символах (default 20000).
    pub max_chars: Option<usize>,
    /// Часовой пояс для дат без смещения: `+03:00` (или `UTC`). Не задан —
    /// локальный пояс исполняющей машины.
    pub tz: Option<String>,
    /// Сколько знаков текста пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReadFileParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    /// Путь к файлу как он хранится в индексе (см. list_files).
    pub path: String,
    /// 1-based, inclusive. None — с начала.
    pub line_start: Option<usize>,
    /// 1-based, inclusive. None — до конца.
    pub line_end: Option<usize>,
    /// Алиас для `line_start` — так называется начало диапазона у встроенных
    /// инструментов чтения и у соседних MCP-серверов. Раньше ключ отбрасывался
    /// молча, и вместо строк 1-5 приходил файл целиком (issue #22).
    pub start_line: Option<usize>,
    /// Алиас для `line_end` (см. `start_line`).
    pub end_line: Option<usize>,
}

/// Свести входные ключи grep-инструментов к одному регулярному выражению.
///
/// Приоритет: `regex` → `query` (алиас) → `pattern`. Последний трактуется как
/// буквальная подстрока без учёта регистра — та же семантика, что у
/// одноимённого параметра `grep_body`: одно имя не должно значить в семействе
/// разное. Пустая строка равносильна незаданному ключу.
///
/// `None` — не задан ни один ключ; вызывающий отдаёт свою подсказку.
pub fn grep_regex_from_params(
    regex: Option<String>,
    query: Option<String>,
    pattern: Option<String>,
) -> Option<String> {
    let filled = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
    if let Some(r) = filled(regex).or_else(|| filled(query)) {
        return Some(r);
    }
    filled(pattern).map(|p| format!("(?i){}", ::regex::escape(&p)))
}

/// Чем искать `grep_body`: `(pattern, regex)`, заполнено одно из двух.
///
/// Приоритет: `pattern` → `regex` → `query` (алиас), так было всегда. Пустая строка
/// уступает заполненному ключу, как в [`grep_regex_from_params`].
pub fn grep_body_criterion(
    pattern: Option<String>,
    regex: Option<String>,
    query: Option<String>,
) -> (Option<String>, Option<String>) {
    let filled = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
    if filled(&pattern) {
        return (pattern, None);
    }
    let used = if filled(&regex) || !filled(&query) {
        regex.or_else(|| query.clone())
    } else {
        query.clone()
    };
    if filled(&used) || pattern.is_none() {
        (None, used)
    } else {
        (pattern, None)
    }
}

/// Свести ключи фильтра по пути к одному значению.
///
/// Приоритет: `path_glob` → `glob` (алиас: так называется тот же фильтр у
/// встроенного поиска в ряде клиентов). Пустая строка равносильна незаданному
/// ключу. Молча отброшенный `glob` — худший исход из возможных: ответ выглядит
/// исправным, а отбор не сработал (issue #22).
pub fn path_glob_from_params(path_glob: Option<String>, glob: Option<String>) -> Option<String> {
    let filled = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
    filled(path_glob).or_else(|| filled(glob))
}

/// Подсказка для ПУСТОЙ выдачи `grep_code`, когда поиск шёл по `pattern=`, а в
/// значении есть метасимволы regex.
///
/// `pattern=` — буквальная подстрока (issue #22), поэтому `a|b` ищется как
/// текст «a|b» и честно даёт ноль. Раньше в такой выдаче единственной
/// конкретной зацепкой была оговорка про oversize, и она уводила в сторону:
/// автор записал несуществующий дефект «файл на 750 КБ выпал из индекса»
/// (issue #23). Подсказка обязана назвать настоящую причину.
fn grep_pattern_meta_hint(p: &GrepCodeParams) -> Option<String> {
    // Пустая строка равносильна незаданному ключу (см. grep_regex_from_params):
    // `regex=""` вместе с `pattern=` — это поиск по pattern, и подсказку он
    // заслуживает так же, как вызов без regex вовсе.
    let filled = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
    if filled(&p.regex) || filled(&p.query) {
        return None;
    }
    let pattern = p.pattern.as_deref().filter(|s| !s.trim().is_empty())?;
    let meta: Vec<String> = ['|', '(', '[', '?', '\\', '^', '$', '+', '*', '.', '{', '}']
        .into_iter()
        .filter(|c| pattern.contains(*c))
        .map(|c| format!("`{}`", c))
        .collect();
    if meta.is_empty() {
        return None;
    }
    Some(format!(
        "0 совпадений: поиск шёл по pattern= — это БУКВАЛЬНАЯ подстрока, \
         а в значении есть метасимволы regex ({}). Если задумана альтернатива, \
         нужен regex= (синтаксис crate regex).",
        meta.join(", ")
    ))
}

/// Дополнить ПУСТУЮ выдачу `grep_code` подсказкой о причине пустоты. Нужен для
/// ответа удалённого узла: там ключ `pattern` уже сведён в `regex`, и причину
/// «значение взято буквально» восстановить нечем (issue #23).
///
/// Ответ, где совпадения есть или который не разбирается как JSON, не трогаем:
/// диагностика не должна ломать выдачу.
fn inject_empty_grep_hint(body: String, hint: Option<String>) -> String {
    let Some(hint) = hint else { return body };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&body) else {
        return body;
    };
    let shown = value.get("shown").and_then(|v| v.as_u64()).or_else(|| {
        value
            .get("result")
            .and_then(|r| r.get("shown"))
            .and_then(|v| v.as_u64())
    });
    if shown != Some(0) {
        return body;
    }
    if let Some(obj) = value.as_object_mut() {
        // Подсказку узла НЕ выбрасываем: в ней число oversize-файлов, которого
        // у нас нет. Свою причину ставим первой — она объясняет сам вызов.
        let combined = match obj.get("hint").and_then(|v| v.as_str()) {
            Some(existing) if !existing.trim().is_empty() => format!("{hint} {existing}"),
            _ => hint,
        };
        obj.insert("hint".to_string(), serde_json::Value::String(combined));
    }
    serde_json::to_string(&value).unwrap_or(body)
}

/// Свести ключи диапазона строк `read_file` к канонической паре.
///
/// Приоритет: `line_start`/`line_end` → `start_line`/`end_line` (имена
/// встроенных инструментов чтения и соседних MCP-серверов).
pub fn read_range_from_params(
    line_start: Option<usize>,
    line_end: Option<usize>,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> (Option<usize>, Option<usize>) {
    (line_start.or(start_line), line_end.or(end_line))
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GrepTextParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    /// Регулярное выражение (синтаксис crate `regex`).
    pub regex: Option<String>,
    /// Алиас для `regex` (частая путаница: модели передают `query`).
    /// Если `regex` не задан — используется `query` как regex.
    pub query: Option<String>,
    /// Буквальная подстрока без учёта регистра — как одноимённый параметр
    /// `grep_body` (подстановочных знаков нет). Берётся, когда не заданы ни
    /// `regex`, ни `query`: модели переносят имя из соседних инструментов
    /// семейства, и без этого ключа вызов терял ход на подсказке.
    pub pattern: Option<String>,
    /// Glob по path. Хотя бы один из {path_glob, language} желателен —
    /// иначе работает full-scan по всем text-файлам.
    pub path_glob: Option<String>,
    /// Алиас для `path_glob` — так называется тот же фильтр у встроенного
    /// поиска в ряде клиентов. Ключ отбрасывался молча, и ответ без отбора
    /// выглядел исправным (issue #22). Если заданы оба, главнее `path_glob`.
    pub glob: Option<String>,
    pub language: Option<String>,
    /// Максимум находок в ответе (default 100; при заданном path_glob/language — 500). При обрезке — `truncated=true`.
    pub limit: Option<usize>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    /// Сколько строк до/после совпадения возвращать в `context`. 0 — без контекста.
    pub context_lines: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GrepCodeParams {
    /// ОБЯЗАТЕЛЕН. Алиас репозитория (из --path alias=dir при запуске сервера).
    /// Без него вызов не пройдёт. Список доступных алиасов — get_stats.
    pub repo: String,
    /// Регулярное выражение (синтаксис crate `regex`).
    pub regex: Option<String>,
    /// Алиас для `regex` (частая путаница: модели передают `query`).
    /// Если `regex` не задан — используется `query` как regex.
    pub query: Option<String>,
    /// Буквальная подстрока без учёта регистра — как одноимённый параметр
    /// `grep_body` (подстановочных знаков нет). Берётся, когда не заданы ни
    /// `regex`, ни `query`: модели переносят имя из соседних инструментов
    /// семейства, и без этого ключа вызов терял ход на подсказке.
    pub pattern: Option<String>,
    /// Glob по path. Хотя бы один из {path_glob, language} желателен —
    /// иначе full-scan по всем code-файлам репо (zstd-decode каждого) дорогой.
    pub path_glob: Option<String>,
    /// Алиас для `path_glob` (см. одноимённое поле `grep_text`): молча
    /// отброшенный ключ опаснее отказа — ответ выглядит исправным, а отбор не
    /// сработал (issue #22).
    pub glob: Option<String>,
    pub language: Option<String>,
    /// Максимум совпадений в ответе. Default 100. При достижении — `truncated=true`.
    pub limit: Option<usize>,
    /// Сколько записей пропустить. Для следующей страницы бери готовый вызов из
    /// `page.next_call` ответа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    /// Сколько строк до/после совпадения возвращать в `context`. 0 — без контекста.
    pub context_lines: Option<usize>,
}

/// Универсальные параметры для federation-форварда extension-tools
/// (`get_object_structure`, `get_form_handlers`, `find_path_bsl` и т.д.).
///
/// Введён в v0.8.1 как замена per-tool routes: extension-tools меняются
/// чаще, чем core, и заводить отдельный route на каждый — лишний шум.
/// `tool_name` — имя tool (например, `"get_object_structure"`),
/// `args` — оригинальные arguments вызова MCP (включая `repo`).
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ExtensionToolParams {
    /// Имя extension-tool как он зарегистрирован в `IndexTool::name()`.
    pub tool_name: String,
    /// Полный набор arguments в формате MCP (произвольный JSON-объект).
    /// `repo` извлекается из этого поля на target-стороне.
    pub args: serde_json::Value,
}

// ── Сервер ───────────────────────────────────────────────────────────────────

/// Read-only MCP-сервер индексатора. Держит N открытых репозиториев
/// (по одному на alias), диспатч по параметру `repo` в каждом tool-call.
///
/// В федеративном режиме (`from_federated`): часть репо может быть remote —
/// для них `RepoEntry.is_local=false`, tool-handler форвардит запрос
/// в `clients` по `ip`.
///
/// Инструменты с массовым режимом и их plural-параметр (`tool`, `plural`).
/// Управляется белым списком `daemon.toml [mcp].mass_mode_tools`: инструмент
/// **в списке** публикует plural-параметр (модель видит/может батчить);
/// **не в списке** — `list_tools` убирает параметр из схемы, `call_tool`
/// отбивает вызов с ним. Пустой список (дефолт v0.28.0) → массовый режим
/// выключен у всех. Причина дефолта-выкл — см. [`crate::daemon_core::config::McpSection`].
pub(crate) const MASS_MODE_PARAMS: &[(&str, &str)] = &[
    ("get_function", "names"),
    ("get_class", "names"),
    ("get_object_structure", "full_names"),
];

/// Поверх жёстко прописанных core-tools (макрос `#[tool_router]`) сервер
/// держит набор «extension-tools» — MCP-инструментов, поставляемых
/// активными `LanguageProcessor`-ами. Их подбор зависит от того, какие
/// языки реально используются репозиториями (`active_languages`):
/// например, BSL-tools (`get_object_structure` и т.д.) попадают в
/// `tools/list` только если хотя бы один репо имеет `language = "bsl"`.
/// Сама интеграция в MCP-протокол (override `list_tools`/`call_tool`)
/// сделана на этапе 1.6.
#[derive(Clone)]
pub struct CodeIndexServer {
    /// Карта alias → RepoEntry. BTreeMap для детерминированного порядка в логах и /health.
    pub repos: Arc<ArcSwap<BTreeMap<String, RepoEntry>>>,
    /// Собственный IP машины (из `serve.toml [me].ip`) — для логов и диагностики.
    pub own_ip: Arc<String>,
    /// Пул HTTP-клиентов к удалённым serve-нодам (lazy init).
    pub clients: Arc<RemoteClientPool>,
    /// Роутер MCP-инструментов (генерируется макросом).
    tool_router: ToolRouter<Self>,
    /// Множество активных языков репозиториев. Обёрнуто в `ArcSwap`,
    /// чтобы file-watch на `daemon.toml` (этап 1.7) мог атомарно
    /// заменить содержимое без блокировок чтения. Тип внутри — `Arc`
    /// для дешёвого клонирования при чтении.
    pub active_languages: Arc<ArcSwap<BTreeSet<String>>>,
    /// Tool-инструменты от активных `LanguageProcessor`-ов. Тоже `ArcSwap`,
    /// так как пересобирается одновременно с `active_languages`.
    pub extension_tools: Arc<ArcSwap<Vec<Arc<dyn IndexTool>>>>,
    /// Реестр процессоров. Хранится отдельно, чтобы `reload_extensions`
    /// мог пересобрать `extension_tools` после изменения `active_languages`.
    /// `None` — legacy-сценарий без registry.
    pub registry: Arc<Option<ProcessorRegistry>>,
    /// Peer клиента для отправки `notifications/tools/list_changed`.
    /// Заполняется в `on_initialized`, очищается при разрыве сессии
    /// (rmcp дёргает `on_initialized` для каждой сессии). Mutex поверх
    /// `Option<Peer>` нужен, потому что `Peer` не Sync без обёртки.
    pub peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
    /// Опциональный whitelist MCP-инструментов из `daemon.toml [tools].enabled`.
    /// `None` — фильтр не применяется (все зарегистрированные tools доступны),
    /// `Some(set)` — в `tools/list` уходят только tools с именами из множества,
    /// а `tools/call` для остальных возвращает `-32602 Invalid params`.
    /// Двойная защита нужна потому, что модель может вызвать tool вне
    /// `tools/list` (из системного промпта/CLAUDE.md) — фильтр в `list_tools`
    /// её не остановит, без проверки в `call_tool` это уйдёт в router.
    pub allowed_tools: Arc<Option<BTreeSet<String>>>,
    /// Белый список инструментов, публикующих массовый режим (`names[]`/
    /// `full_names[]`). Пустой (дефолт с v0.28.0) → массовый режим выключен у
    /// всех: `list_tools` убирает plural-параметр из схемы, `call_tool`
    /// отбивает вызов с ним. Управляется `daemon.toml [mcp].mass_mode_tools`.
    /// Перечень массовых инструментов — [`MASS_MODE_PARAMS`].
    pub mass_mode_tools: Arc<BTreeSet<String>>,
    /// Алиас репозитория по умолчанию из `daemon.toml [mcp].default_repo`.
    /// Подставляется в `arguments` инструмента, принимающего `repo`, когда
    /// клиент `repo` не передал (шаг «0c» в `call_tool`). `None` — умолчание
    /// не задано: подходит единственный репозиторий, когда он один; при
    /// нескольких репо вызов без `repo` отклоняется с перечнем доступных
    /// алиасов. Хранится в `Arc<Option<..>>`, чтобы разделяться клонами
    /// сервера на сессии.
    pub default_repo: Arc<Option<String>>,
    /// Предел времени одного вызова инструмента из `daemon.toml
    /// [mcp].tool_timeout_sec`. `None` — предел выключен (значение `0` в
    /// конфиге). По истечении предела вызов прерывается, клиент получает
    /// ошибку, а соединение возвращается в пул: иначе зависший обработчик
    /// держит соединение (и открытое чтение базы) и не даёт демону схлопнуть
    /// журнал WAL.
    pub tool_timeout: Option<Duration>,
    /// In-process кэш результатов tool-вызовов (встроенная форма прокси
    /// mcp-cache-ci для ci-цепочки). Общий на все сессии (поле `Arc`, сервер
    /// клонируется на сессию). Кэшируются только LOCAL-репо (federation
    /// инвалидируется на удалённой ноде, не локальным watcher'ом). Инвалидация
    /// — по scope (repo) через `/invalidate` от демона при переиндексации.
    pub cache: Arc<ServeCache>,
    /// Сессионный дедуп ре-доставки строк результата (ключ — mcp-session-id).
    /// Общий на сессии (Arc), состояние внутри ключуется по session_id.
    pub dedup: Arc<SessionDedup>,
    /// Итог последней попытки перечитать федеративные конфиги. В монорежиме
    /// и до первой попытки остаётся `None`.
    pub config_reload: Arc<ArcSwapOption<crate::federation::reload::ReloadResult>>,
    pub(crate) serve_config_warning: Option<&'static str>,
    /// Снимок доступного обновления от демона и учёт напоминаний по сессиям
    /// (см. [`update_notice`]). Общий на все клоны сервера.
    pub(crate) update_notices: Arc<update_notice::UpdateNotices>,
}

impl CodeIndexServer {
    /// Роутер core-инструментов с пометкой `readOnlyHint` на каждом — см.
    /// [`mark_read_only`].
    fn read_only_tool_router() -> ToolRouter<Self> {
        let mut router = Self::tool_router();
        for route in router.map.values_mut() {
            mark_read_only(&mut route.attr);
        }
        router
    }

    /// Создать сервер из уже собранной карты репо. own_ip и clients задаются
    /// дефолтами для legacy-сценария (моно-режим, локальный пул).
    /// Активные языки и extension-tools вычисляются по `RepoEntry.language`
    /// (если у каких-то записей оно заполнено), но без `ProcessorRegistry`
    /// extension-tools остаётся пустым.
    pub fn with_repos(repos: BTreeMap<String, RepoEntry>) -> Self {
        let active_languages = collect_active_languages(&repos);
        Self {
            repos: Arc::new(ArcSwap::from_pointee(repos)),
            own_ip: Arc::new(LEGACY_OWN_IP.to_string()),
            clients: Arc::new(RemoteClientPool::with_defaults()),
            tool_router: Self::read_only_tool_router(),
            active_languages: Arc::new(ArcSwap::from_pointee(active_languages)),
            extension_tools: Arc::new(ArcSwap::from_pointee(Vec::new())),
            registry: Arc::new(None),
            peer: Arc::new(Mutex::new(None)),
            allowed_tools: Arc::new(None),
            mass_mode_tools: Arc::new(BTreeSet::new()),
            default_repo: Arc::new(None),
            tool_timeout: Some(Duration::from_secs(120)),
            // TTL 3600с — подстраховка; основной механизм корректности —
            // инвалидация по scope от демона при переиндексации.
            cache: Arc::new(ServeCache::new(3600, true)),
            dedup: Arc::new(SessionDedup::new(true)),
            config_reload: Arc::new(ArcSwapOption::empty()),
            serve_config_warning: None,
            update_notices: Arc::default(),
        }
    }

    /// Создать сервер из карты репо и реестра процессоров.
    /// Активные языки берутся из `RepoEntry.language`; extension-tools
    /// собираются из `additional_tools()` каждого зарегистрированного
    /// процессора, чьё имя входит в множество активных языков.
    pub fn with_repos_and_registry(
        mut repos: BTreeMap<String, RepoEntry>,
        registry: ProcessorRegistry,
    ) -> Self {
        attach_processors(&mut repos, Some(&registry));
        let active_languages = collect_active_languages(&repos);
        let extension_tools = collect_extension_tools(&active_languages, &registry);
        Self {
            repos: Arc::new(ArcSwap::from_pointee(repos)),
            own_ip: Arc::new(LEGACY_OWN_IP.to_string()),
            clients: Arc::new(RemoteClientPool::with_defaults()),
            tool_router: Self::read_only_tool_router(),
            active_languages: Arc::new(ArcSwap::from_pointee(active_languages)),
            extension_tools: Arc::new(ArcSwap::from_pointee(extension_tools)),
            registry: Arc::new(Some(registry)),
            peer: Arc::new(Mutex::new(None)),
            allowed_tools: Arc::new(None),
            mass_mode_tools: Arc::new(BTreeSet::new()),
            default_repo: Arc::new(None),
            tool_timeout: Some(Duration::from_secs(120)),
            // TTL 3600с — подстраховка; основной механизм корректности —
            // инвалидация по scope от демона при переиндексации.
            cache: Arc::new(ServeCache::new(3600, true)),
            dedup: Arc::new(SessionDedup::new(true)),
            config_reload: Arc::new(ArcSwapOption::empty()),
            serve_config_warning: None,
            update_notices: Arc::default(),
        }
    }

    /// Федеративный конструктор: принимает реестр из `federation::repos::merge`,
    /// собственный IP, опциональный реестр процессоров и мапу local-aliases →
    /// language (из daemon.toml). Для local-записей открывает SQLite read-only
    /// и проставляет `RepoEntry.language` из `local_languages`, чтобы
    /// `collect_active_languages` нашёл нужные языки и conditional registration
    /// зарегистрировал extension-tools (`get_object_structure` и др.) в
    /// `tools/list`. Для remote-записей storage/root_path/language=None —
    /// они приходят через federation, активный язык по ним неизвестен.
    pub fn from_federated(
        repos: Vec<FederatedRepo>,
        own_ip: String,
        registry: Option<ProcessorRegistry>,
        local_languages: BTreeMap<String, String>,
        pool_cfg: PoolConfig,
    ) -> anyhow::Result<Self> {
        let map = build_federated_repo_map(
            repos,
            registry.as_ref(),
            &local_languages,
            pool_cfg,
            None,
            false,
        )?;
        let active_languages = collect_active_languages(&map);
        let extension_tools = match registry.as_ref() {
            Some(reg) => collect_extension_tools(&active_languages, reg),
            None => Vec::new(),
        };
        Ok(Self {
            repos: Arc::new(ArcSwap::from_pointee(map)),
            own_ip: Arc::new(own_ip),
            clients: Arc::new(RemoteClientPool::with_defaults()),
            tool_router: Self::read_only_tool_router(),
            active_languages: Arc::new(ArcSwap::from_pointee(active_languages)),
            extension_tools: Arc::new(ArcSwap::from_pointee(extension_tools)),
            registry: Arc::new(registry),
            peer: Arc::new(Mutex::new(None)),
            allowed_tools: Arc::new(None),
            mass_mode_tools: Arc::new(BTreeSet::new()),
            default_repo: Arc::new(None),
            tool_timeout: Some(Duration::from_secs(120)),
            // TTL 3600с — подстраховка; основной механизм корректности —
            // инвалидация по scope от демона при переиндексации.
            cache: Arc::new(ServeCache::new(3600, true)),
            dedup: Arc::new(SessionDedup::new(true)),
            config_reload: Arc::new(ArcSwapOption::empty()),
            serve_config_warning: None,
            update_notices: Arc::default(),
        })
    }

    /// Удобство: собрать сервер из массива (alias, root_path, db_path),
    /// открывая все БД read-only. Все репо считаются local на 127.0.0.1
    /// (моно-режим, обратная совместимость с rc5).
    pub fn open_readonly_multi(entries: Vec<(String, PathBuf, PathBuf)>) -> anyhow::Result<Self> {
        let mut map = BTreeMap::new();
        for (alias, root_path, db_path) in entries {
            let storage = StoragePool::open_or_defer(&db_path, PoolConfig::default());
            map.insert(
                alias,
                RepoEntry {
                    root_path: Some(root_path),
                    storage: Some(storage),
                    ip: LEGACY_OWN_IP.to_string(),
                    port: crate::federation::client::DEFAULT_REMOTE_PORT,
                    is_local: true,
                    language: None,
                    processor: None,
                    git_config: RepoGitConfig::default(),
                },
            );
        }
        Ok(Self::with_repos(map))
    }

    /// Legacy-совместимый конструктор: одно репо под алиасом `default`.
    pub fn open_readonly(root_path: PathBuf, db_path: &Path) -> anyhow::Result<Self> {
        Self::open_readonly_multi(vec![(
            "default".to_string(),
            root_path,
            db_path.to_path_buf(),
        )])
    }

    /// Конструктор для тестов/встраивания — принимает уже открытое хранилище под alias.
    pub fn with_storage(alias: impl Into<String>, root_path: PathBuf, storage: Storage) -> Self {
        let mut map = BTreeMap::new();
        map.insert(
            alias.into(),
            RepoEntry {
                root_path: Some(root_path),
                storage: Some(StoragePool::single(storage)),
                ip: LEGACY_OWN_IP.to_string(),
                port: crate::federation::client::DEFAULT_REMOTE_PORT,
                is_local: true,
                language: None,
                processor: None,
                git_config: RepoGitConfig::default(),
            },
        );
        Self::with_repos(map)
    }

    /// Список алиасов для описаний и диагностики.
    pub fn repo_aliases(&self) -> Vec<String> {
        self.repos.load().keys().cloned().collect()
    }

    /// Принимает ли инструмент обязательный параметр `repo`.
    ///
    /// Основные инструменты (tool_router) берутся из реестра роутера,
    /// extension-инструменты — из `self.extension_tools` (`input_schema()`).
    /// Признак — схема объявляет обязательный `repo` (ключ есть в `properties`
    /// и он же перечислен в `required`). `get_stats`, где `repo` опционален,
    /// и `health` без параметров сюда не попадают: подстановка умолчания им
    /// не нужна (без `repo` `get_stats` осмысленно отдаёт сводку по всем репо).
    fn tool_accepts_repo(&self, name: &str) -> bool {
        if let Some(tool) = self.tool_router.get(name) {
            return schema_declares_repo(&tool.input_schema);
        }
        let snapshot = self.extension_tools.load();
        match snapshot.iter().find(|t| t.name() == name) {
            Some(ext) => match ext.input_schema() {
                serde_json::Value::Object(map) => schema_declares_repo(&map),
                _ => false,
            },
            None => false,
        }
    }

    /// Builder для опционального whitelist'а MCP-инструментов
    /// (`daemon.toml [tools].enabled`).
    ///
    /// - `None` (или метод не вызван) → фильтр выключен, все зарегистрированные
    ///   tools отдаются в `tools/list` и доступны через `tools/call`.
    /// - `Some(set)` → в `tools/list` уходят только tools с именами из множества;
    ///   `tools/call` для tools вне набора возвращает ошибку
    ///   `-32602 Invalid params` с пояснением «tool 'X' is disabled by
    ///   `[tools].enabled` whitelist in daemon.toml».
    ///
    /// Пустое множество (`Some(BTreeSet::new())`) трактуется буквально —
    /// **ни один tool не доступен**. Если намерение — «снять фильтр», передавайте
    /// `None`, не пустой `Some`. На уровне `daemon.toml` пустой `enabled = []`
    /// в `cli.rs` маппится в `None` (см. конвертацию в `Commands::Serve`),
    /// поэтому пользователь не может случайно отключить вообще всё через
    /// пустой массив.
    pub fn with_allowed_tools(mut self, allowed: Option<BTreeSet<String>>) -> Self {
        self.allowed_tools = Arc::new(allowed);
        self
    }

    /// Применить whitelist tools из списка имён (типично из
    /// `daemon.toml [tools].enabled`).
    ///
    /// Это convenience-обёртка над [`Self::validate_whitelist`] +
    /// [`Self::with_allowed_tools`]: преобразует список в множество,
    /// логирует количество известных/неизвестных tools, при опечатках
    /// печатает warning, и устанавливает whitelist. Используется обоими
    /// ветками `code-index serve` (federation и моно) — это единственная
    /// точка интеграции с `daemon.toml [tools]`.
    ///
    /// Поведение:
    /// - Пустой `enabled` → фильтр выключен (`allowed_tools = None`),
    ///   все tools доступны. Лог: `[tools].enabled пуст — whitelist выключен`.
    /// - Непустой → фильтр применяется. Лог: `whitelist активен: N известных
    ///   tools разрешены (M в списке)`. Если в списке есть имена, не
    ///   соответствующие ни одному зарегистрированному tool, печатается
    ///   warning (но сервер запускается — неизвестные имена просто не
    ///   повлияют ни на что).
    ///
    /// Метод **потребляет self и возвращает Self** — удобно для chain'а
    /// после конструктора:
    /// ```ignore
    /// let server = CodeIndexServer::from_federated(...)?
    ///     .apply_tools_whitelist(&daemon_cfg.tools.enabled);
    /// ```
    pub fn apply_tools_whitelist(self, enabled: &[String]) -> Self {
        if enabled.is_empty() {
            tracing::info!("[tools].enabled пуст — whitelist выключен, все tools доступны");
            return self;
        }
        let allowed: BTreeSet<String> = enabled.iter().cloned().collect();
        let unknown = self.validate_whitelist(&allowed);
        if !unknown.is_empty() {
            tracing::warn!(
                "[tools].enabled содержит неизвестные имена tools (опечатка?): {:?}. \
                 Сервер запущен, но эти имена ни на что не повлияют — реальных tools \
                 с такими именами не зарегистрировано.",
                unknown
            );
        }
        let known_count = allowed.len().saturating_sub(unknown.len());
        tracing::info!(
            "[tools].enabled whitelist активен: {} известных tools разрешены ({} в списке)",
            known_count,
            allowed.len(),
        );
        self.with_allowed_tools(Some(allowed))
    }

    /// Builder: белый список инструментов с массовым режимом
    /// (`names[]`/`full_names[]`). Пустой набор (дефолт) → массовый режим
    /// выключен у всех. См. [`MASS_MODE_PARAMS`] и [`Self::apply_mass_mode_tools`].
    pub fn with_mass_mode_tools(mut self, tools: BTreeSet<String>) -> Self {
        self.mass_mode_tools = Arc::new(tools);
        self
    }

    /// Применить белый список массового режима из `daemon.toml [mcp].mass_mode_tools`.
    /// Пустой список → массовый режим выключен у всех (дефолт). Имена вне
    /// набора массовых инструментов ([`MASS_MODE_PARAMS`]) игнорируются с
    /// warning. Единственная точка интеграции с `[mcp]` для обеих веток serve.
    pub fn apply_mass_mode_tools(self, names: &[String]) -> Self {
        if names.is_empty() {
            tracing::info!(
                "[mcp].mass_mode_tools пуст — массовый режим выключен у всех инструментов"
            );
            return self.with_mass_mode_tools(BTreeSet::new());
        }
        let known: BTreeSet<&str> = MASS_MODE_PARAMS.iter().map(|(n, _)| *n).collect();
        let unknown: Vec<&String> = names
            .iter()
            .filter(|n| !known.contains(n.as_str()))
            .collect();
        if !unknown.is_empty() {
            tracing::warn!(
                "[mcp].mass_mode_tools содержит имена без массового режима (опечатка?): {:?}. \
                 Массовый режим есть только у: {:?}",
                unknown,
                known
            );
        }
        let set: BTreeSet<String> = names.iter().cloned().collect();
        tracing::info!(
            "[mcp].mass_mode_tools активен: массовый режим включён для {:?}",
            set
        );
        self.with_mass_mode_tools(set)
    }

    /// Применить настройку сессионного отсева повторной выдачи из
    /// `daemon.toml [mcp].dedup_enabled`. Секции нет → включён (дефолт).
    /// Единственная точка интеграции для обеих веток serve.
    pub fn apply_dedup_enabled(mut self, enabled: bool) -> Self {
        if enabled {
            tracing::info!(
                "[mcp].dedup_enabled = true — сессионный отсев повторной выдачи включён"
            );
        } else {
            tracing::info!(
                "[mcp].dedup_enabled = false — сессионный отсев выключен, результаты идут как есть"
            );
        }
        self.dedup = Arc::new(SessionDedup::new(enabled));
        self
    }

    /// Применить предел времени одного вызова инструмента из `daemon.toml
    /// [mcp].tool_timeout_sec`. `0` → предел выключен (вызов ждёт сколько
    /// угодно). Предел нужен, чтобы зависший обработчик не держал соединение
    /// пула и не мешал демону схлопнуть журнал WAL. Единственная точка
    /// интеграции `[mcp]` для обеих веток serve.
    pub fn apply_tool_timeout_sec(mut self, secs: u64) -> Self {
        if secs == 0 {
            tracing::info!(
                "[mcp].tool_timeout_sec = 0 — предел времени вызова инструмента выключен"
            );
            self.tool_timeout = None;
        } else {
            tracing::info!(
                "[mcp].tool_timeout_sec = {} — предел времени одного вызова инструмента",
                secs
            );
            self.tool_timeout = Some(Duration::from_secs(secs));
        }
        self
    }

    /// Применить алиас по умолчанию из `daemon.toml [mcp].default_repo`.
    /// Пустая строка (и отсутствие настройки) трактуются как «умолчания нет».
    /// Значение сохраняется даже если такого алиаса сейчас нет среди репо —
    /// таблица репозиториев перечитывается на лету, и настройка догонит её;
    /// при этом пишется warning. Единственная точка интеграции `[mcp]` для
    /// обеих веток serve.
    pub fn apply_default_repo(mut self, alias: Option<&str>) -> Self {
        let configured: Option<String> = alias
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let known = match configured.as_deref() {
            Some(a) => self.repos.load().contains_key(a),
            None => false,
        };
        match configured.as_deref() {
            Some(a) if known => {
                tracing::info!(
                    "[mcp].default_repo = '{}' — подставляется в вызовы без параметра `repo`",
                    a
                );
            }
            Some(a) => {
                tracing::warn!(
                    "[mcp].default_repo = '{}' не найден среди репозиториев {:?}. \
                     Значение сохранено: таблица репозиториев перечитывается на лету, \
                     до тех пор вызов без `repo` разрешится по общим правилам.",
                    a,
                    self.repo_aliases()
                );
            }
            None => {
                tracing::info!(
                    "[mcp].default_repo не задан — вызов без `repo` возможен только при единственном репозитории"
                );
            }
        }
        self.default_repo = Arc::new(configured);
        self
    }

    /// Эффективный алиас по умолчанию для вызова без `repo`.
    ///
    /// Заданный `[mcp].default_repo`, если он есть в текущей таблице репо;
    /// иначе — единственный репозиторий, когда он один. Несколько репо без
    /// (или с несуществующей) настройкой → `None`: первый по списку не берётся.
    /// Вычисляется на каждый вызов — таблица меняется при перечитке конфигов.
    pub(crate) fn effective_default_repo(&self) -> Option<String> {
        let snapshot = self.repos.load();
        if let Some(configured) = self.default_repo.as_deref() {
            if snapshot.contains_key(configured) {
                return Some(configured.to_string());
            }
        }
        if snapshot.len() == 1 {
            return snapshot.keys().next().cloned();
        }
        None
    }

    /// Проверить, какие имена из whitelist'а НЕ соответствуют ни одному
    /// зарегистрированному tool (опечатки, удалённые tools).
    ///
    /// Возвращает отсортированный список «неизвестных» имён. Сервер
    /// использует это для warning при старте; неизвестные имена не
    /// блокируют запуск, потому что в обычной работе они просто ни на
    /// что не повлияют (никакой реальный tool с таким именем не
    /// зарегистрирован → фильтрация для него тривиально проходит).
    pub fn validate_whitelist(&self, whitelist: &BTreeSet<String>) -> Vec<String> {
        let mut known: BTreeSet<String> = self
            .tool_router
            .list_all()
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        let snapshot = self.extension_tools.load();
        for ext in snapshot.iter() {
            known.insert(ext.name().to_string());
        }
        let mut unknown: Vec<String> = whitelist
            .iter()
            .filter(|name| !known.contains(name.as_str()))
            .cloned()
            .collect();
        unknown.sort();
        unknown
    }

    /// Имена активных языков. Возвращает копию (через клонирование строк),
    /// так как `ArcSwap::load()` отдаёт guard, а не статический срез.
    pub fn active_language_names(&self) -> Vec<String> {
        self.active_languages.load().iter().cloned().collect()
    }

    /// Сколько extension-tools поставлено активными процессорами.
    /// Удобно для тестов и для логирования.
    pub fn extension_tools_count(&self) -> usize {
        self.extension_tools.load().len()
    }

    /// Пересобрать active_languages и extension_tools и атомарно
    /// подменить через `ArcSwap`. После подмены, если состав активных
    /// языков изменился, отправляется `notifications/tools/list_changed`
    /// по сохранённому peer (если он есть).
    ///
    /// `new_active_languages` приходит снаружи: file-watch на `daemon.toml`
    /// читает обновлённый конфиг и собирает множество явных или
    /// auto-detected языков по всем `[[paths]]`. Сервер сам не парсит
    /// конфиг — он только реагирует на готовые данные.
    pub async fn reload_extensions(&self, new_active_languages: BTreeSet<String>) {
        let registry_opt = self.registry.as_ref().as_ref();
        let new_tools = match registry_opt {
            Some(reg) => collect_extension_tools(&new_active_languages, reg),
            None => Vec::new(),
        };

        let prev_languages = self.active_languages.load_full();
        let changed = (*prev_languages) != new_active_languages;

        self.active_languages.store(Arc::new(new_active_languages));
        self.extension_tools.store(Arc::new(new_tools));

        if changed {
            tracing::info!(
                "Состав активных языков изменился: {:?} → {:?}. Отправляю tools/list_changed.",
                prev_languages.iter().collect::<Vec<_>>(),
                self.active_languages.load().iter().collect::<Vec<_>>()
            );
            self.notify_tools_changed_if_peer().await;
        }
    }

    /// Проставить local-записям язык из `languages` (алиас → язык) и заново
    /// привязать процессоры. Remote-записи и записи, чьего алиаса нет в карте,
    /// остаются как были. Карта подменяется атомарно и только при изменении.
    pub(crate) fn apply_repo_languages(&self, languages: &BTreeMap<String, String>) {
        let old = self.repos.load_full();
        let mut map = (*old).clone();
        let mut changed = false;
        for (alias, entry) in map.iter_mut() {
            if !entry.is_local {
                continue;
            }
            if let Some(lang) = languages.get(alias) {
                if entry.language.as_deref() != Some(lang.as_str()) {
                    entry.language = Some(lang.clone());
                    changed = true;
                }
            }
        }
        if changed {
            attach_processors(&mut map, self.registry.as_ref().as_ref());
            self.repos.store(Arc::new(map));
        }
    }

    /// Атомарно применить настройки git-слоя к локальным записям.
    ///
    /// Записи, которых нет в `configs` (алиас исчез из `[[paths]]`), получают
    /// выключенное состояние с путём по умолчанию; remote-записи не трогаются
    /// вовсе — их конфигурация живёт на исполняющей ноде. Карта подменяется
    /// одним `store` и только если хоть одна запись изменилась.
    pub fn apply_repo_git_configs(&self, configs: &BTreeMap<String, RepoGitConfig>) {
        let old = self.repos.load_full();
        let mut map = (*old).clone();
        let mut changed = false;
        for (alias, entry) in map.iter_mut() {
            if !entry.is_local {
                continue;
            }
            let desired = configs.get(alias).cloned().unwrap_or_default();
            if entry.git_config != desired {
                entry.git_config = desired;
                changed = true;
            }
        }
        if changed {
            self.repos.store(Arc::new(map));
        }
    }

    /// Отправить `notifications/tools/list_changed` по сохранённому peer.
    /// Если peer не сохранён (клиент ещё не подключился или сессия
    /// уже завершилась) — просто пишем info в лог. Ошибки отправки
    /// логируем как warning, но не пробрасываем — это «информирующее»
    /// уведомление, его потеря не должна валить операцию rebuild.
    pub async fn notify_tools_changed_if_peer(&self) {
        let peer_guard = self.peer.lock().await;
        match peer_guard.as_ref() {
            Some(peer) => {
                if let Err(e) = peer.notify_tool_list_changed().await {
                    tracing::warn!("notify_tool_list_changed: {}", e);
                }
            }
            None => {
                tracing::info!(
                    "tools/list_changed: peer не сохранён (клиент не подключён или ещё не initialized)"
                );
            }
        }
    }

    /// Получить RepoEntry по alias или вернуть ToolUnavailable::UnknownRepo JSON.
    pub(crate) fn resolve_repo(&self, alias: &str) -> Result<RepoEntry, String> {
        let entry = self.repos.load().get(alias).cloned();
        entry.ok_or_else(|| {
            tools::format_unavailable(crate::daemon_core::ipc::ToolUnavailable::UnknownRepo {
                message: unknown_repo_message(alias, &self.repo_aliases()),
            })
        })
    }
}

/// Сообщение `unknown_repo` — одно на все ветки.
///
/// `get_stats` разбирает алиас сам, до `resolve_repo`, и своя строка там
/// расходилась с общей: `health` и `grep_code` объясняли, что список алиасов
/// снят при старте `serve`, а `get_stats` с чужим алиасом отвечал прежним
/// текстом (issue #23 — «правка daemon.toml не видна» упиралась именно в него).
pub(crate) fn unknown_repo_message(alias: &str, aliases: &[String]) -> String {
    format!("Неизвестный repo '{alias}'. Доступные: {aliases:?}. {REPO_ALIASES_NOTE}")
}

pub(crate) const REPO_ALIASES_NOTE: &str = "Список алиасов зависит от того, как запущен serve. \
    Без serve.toml: измените --path alias=dir или [[paths]] в файле из --config и перезапустите serve, адреса /reload у него в этом режиме нет. \
    С serve.toml (федеративный HTTP-режим): для нового локального алиаса добавьте [[paths]] и в daemon.toml (путь), и в serve.toml (алиас и IP), serve перечитает их сам; если изменения не видны, вызовите POST /reload на HTTP-порту serve. \
    POST /reload на порту демона перечитывает его конфигурацию и не обновляет список алиасов serve.";

// ── Conditional registration helpers ──────────────────────────────────────
//
// Эти функции собирают «активные» языки и tools из репо-карты и реестра
// процессоров. Активный = есть хотя бы одно репо с `language = X`.
// extension-tools — сумма `additional_tools()` всех активных процессоров.
//
// В реестре могут быть процессоры, чьи языки сейчас не используются
// (например, BSL-процессор в `bsl-indexer`, но `daemon.toml` сейчас
// содержит только Python-репо). Их tools не попадают в `extension_tools`
// — клиент не должен видеть невалидных вариантов.

/// Проставить каждому local-репо процессор его языка. Делается один раз при
/// сборке сервера: tool-слой обращается к процессору по каждому вызову
/// (декларативные привязки), и искать его в реестре каждый раз незачем.
/// Для remote-репо и репо без языка поле остаётся `None`.
pub(crate) fn attach_processors(
    repos: &mut BTreeMap<String, RepoEntry>,
    registry: Option<&ProcessorRegistry>,
) {
    let Some(registry) = registry else { return };
    for entry in repos.values_mut() {
        if !entry.is_local {
            continue;
        }
        entry.processor = entry
            .language
            .as_deref()
            .and_then(|lang| registry.get(lang))
            .cloned();
    }
}

/// Собрать полный снимок федеративной таблицы. При reload неизменившиеся
/// локальные записи переиспользуют прежний пул, а для новых путей функция
/// проверяет корень и при необходимости создаёт только `.code-index/index.db`.
pub(crate) fn build_federated_repo_map(
    repos: Vec<FederatedRepo>,
    registry: Option<&ProcessorRegistry>,
    local_languages: &BTreeMap<String, String>,
    pool_cfg: PoolConfig,
    previous: Option<&BTreeMap<String, RepoEntry>>,
    create_missing_db: bool,
) -> anyhow::Result<BTreeMap<String, RepoEntry>> {
    let mut map = BTreeMap::new();
    for repo in repos {
        let alias = repo.alias.clone();
        let entry = if repo.is_local {
            let root = repo.root_path.ok_or_else(|| {
                anyhow::anyhow!(
                    "Локальный репо '{}' (ip={}) без root_path — баг merge.",
                    alias,
                    repo.ip
                )
            })?;
            let db_path = repo.db_path.ok_or_else(|| {
                anyhow::anyhow!(
                    "Локальный репо '{}' (ip={}) без db_path — баг merge.",
                    alias,
                    repo.ip
                )
            })?;
            let reused = previous
                .and_then(|old| old.get(&alias))
                .filter(|old| old.is_local && old.root_path.as_ref() == Some(&root))
                .and_then(|old| old.storage.clone());
            let storage = match reused {
                Some(storage) => storage,
                None => {
                    if create_missing_db {
                        if !root.is_dir() {
                            anyhow::bail!(
                                "Корень локального репо '{}' не существует или не является каталогом: {}",
                                alias,
                                root.display()
                            );
                        }
                        if !db_path.exists() {
                            std::fs::create_dir_all(db_path.parent().ok_or_else(|| {
                                anyhow::anyhow!(
                                    "У {} нет родительского каталога",
                                    db_path.display()
                                )
                            })?)?;
                            let storage = Storage::open_file(&db_path)?;
                            drop(storage);
                        }
                    }
                    // Перечитка принимает новый список целиком или никак, а при запуске
                    // одна неисправная база не должна останавливать остальные.
                    if previous.is_some() {
                        StoragePool::open_file_readonly(&db_path, pool_cfg)?
                    } else {
                        StoragePool::open_or_defer(&db_path, pool_cfg)
                    }
                }
            };
            RepoEntry {
                root_path: Some(root),
                storage: Some(storage),
                ip: repo.ip,
                port: repo.port,
                is_local: true,
                language: local_languages.get(&alias).cloned(),
                processor: None,
                git_config: repo.git_config,
            }
        } else {
            RepoEntry {
                root_path: None,
                storage: None,
                ip: repo.ip,
                port: repo.port,
                is_local: false,
                language: None,
                processor: None,
                git_config: RepoGitConfig::default(),
            }
        };
        map.insert(alias, entry);
    }
    attach_processors(&mut map, registry);
    Ok(map)
}

fn collect_active_languages(repos: &BTreeMap<String, RepoEntry>) -> BTreeSet<String> {
    repos.values().filter_map(|e| e.language.clone()).collect()
}

fn collect_extension_tools(
    active_languages: &BTreeSet<String>,
    registry: &ProcessorRegistry,
) -> Vec<Arc<dyn IndexTool>> {
    let mut out = Vec::new();
    for proc in registry.iter() {
        if active_languages.contains(proc.name()) {
            for t in proc.additional_tools() {
                out.push(t);
            }
        }
    }
    out
}

/// Сборка ответа массового режима get_function/get_class из результатов
/// `tools::mass_map`: порядок элементов = порядок имён в запросе, ошибка
/// отдельного элемента — `{error}` на его позиции, не валит весь батч.
fn mass_rows_to_results(rows: Vec<Result<String, String>>) -> String {
    // Зависимости всей пачки: объединение по элементам (M-13). Раньше служебное
    // поле просто выбрасывалось, и ответ массового режима не был привязан ни к
    // одному файлу: точечная инвалидация кэша до него не доставала, а проверка
    // «ответ построен на не догнавшем индексе» не выполнялась вовсе — спасал
    // только короткий срок хранения для ответов без зависимостей.
    let mut dependent_files: BTreeSet<String> = BTreeSet::new();
    let mut file_mtimes = serde_json::Map::new();
    let results: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|row| match row {
            Ok(one) => {
                let mut v = serde_json::from_str::<serde_json::Value>(&one)
                    .unwrap_or(serde_json::Value::String(one));
                // tools::* оборачивают ответ в {_meta, result(, hint)}. Из элемента
                // служебное поле снимаем (иначе N копий мусора в ответе модели),
                // но не теряем — переносим в общее `_meta` пачки.
                if let Some(o) = v.as_object_mut() {
                    if let Some(meta) = o.remove("_meta") {
                        if let Some(files) = meta.get("dependent_files").and_then(|d| d.as_array())
                        {
                            dependent_files
                                .extend(files.iter().filter_map(|f| f.as_str().map(String::from)));
                        }
                        if let Some(mt) = meta.get("file_mtimes").and_then(|m| m.as_object()) {
                            for (path, mtime) in mt {
                                file_mtimes.insert(path.clone(), mtime.clone());
                            }
                        }
                    }
                }
                v
            }
            Err(e) => serde_json::json!({ "error": e }),
        })
        .collect();
    serde_json::json!({
        "results": results,
        "_meta": {
            "dependent_files": dependent_files.into_iter().collect::<Vec<String>>(),
            "file_mtimes": file_mtimes,
        },
    })
    .to_string()
}

// ── MCP tools ──────────────────────────────────────────────────────────────
//
// В каждом data-handler:
//   1. `resolve_repo` — найти RepoEntry по alias или вернуть JSON-ошибку.
//   2. Если `entry.is_local == false` — форвард через `federation::dispatcher`
//      на удалённый serve по `entry.ip` (порт 8011, тот же endpoint /federate/<tool>).
//   3. Иначе — позвать `tools::*`, которая читает локальный SQLite.
//
// `health` не форвардится — это диагностика локального процесса.

#[tool_router]
impl CodeIndexServer {
    #[tool(
        description = "Нечёткий FTS-поиск функций по СЛОВАМ (bm25, OR между словами, префиксные термы): имя важнее qualified_name/docstring. Принимает и точное имя, и описание из слов ('расчёт цены продажи реализация'); запрос из одного имени ставит функции с этим именем (без учёта регистра) первыми. Выдача БЕЗ тел — только локации (имя/путь/строки/сигнатура/обрезанный docstring). Тело конкретной функции — get_function; локации по ТОЧНОМУ имени — find_symbol; regex по коду — grep_code. path_glob — фильтр по пути. При 0 совпадений — hint; на BSL-репо он подсказывает search_terms (поиск процедур по смысловым термам)."
    )]
    async fn search_function(&self, Parameters(p): Parameters<SearchParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "search_function",
                &p,
            )
            .await;
        }
        tools::search_function(
            &entry,
            p.query,
            page::Window::new(p.limit, p.offset),
            p.language,
            p.path_glob,
        )
        .await
    }

    #[tool(
        description = "Нечёткий FTS-поиск классов/структур по СЛОВАМ (bm25): имя важнее docstring; запрос из одного имени ставит классы с этим именем (без учёта регистра) первыми. Выдача БЕЗ тел — только локации (имя/путь/строки/bases). Тело конкретного класса — get_class; локации по ТОЧНОМУ имени — find_symbol. path_glob — фильтр по пути. При 0 совпадений — hint."
    )]
    async fn search_class(&self, Parameters(p): Parameters<SearchParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "search_class",
                &p,
            )
            .await;
        }
        tools::search_class(
            &entry,
            p.query,
            page::Window::new(p.limit, p.offset),
            p.language,
            p.path_glob,
        )
        .await
    }

    #[tool(
        description = "Тело функции по ТОЧНОМУ имени (с исходником). Уникальное имя → одно тело. НЕуникальное (совпадений > порога) → тела опускаются, возвращаются локации + hint: уточните path_glob к нужному файлу. Навигация «где символ» без тел — find_symbol; поиск по словам — search_function. Возвращает JSON-массив FunctionRecord (или облегчённые локации при множестве). МАССОВЫЙ РЕЖИМ ('names'): батчи список ТОЛЬКО когда точно нужны тела ВСЕХ этих функций и результат одной не отменит надобность в остальных (например, правишь их все). Если ОТБИРАЕШЬ, какие из кандидатов релевантны, — НЕ батчи, бери по одному с остановкой по ходу. Сомневаешься — по одному. Ответ на батч — {results:[...]} в порядке запроса."
    )]
    async fn get_function(&self, Parameters(p): Parameters<MultiNameParams>) -> String {
        let p = p.normalize_path_alias();
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "get_function",
                &p,
            )
            .await;
        }
        if let Some(names) = p.names {
            // Массовый режим — конкуррентно: каждый элемент берёт своё соединение
            // из пула и исполняется в spawn_blocking (tools::mass_map). Статус
            // папки проверяется один раз на весь батч.
            if let Some(json) = tools::check_path_status_text(&entry).await {
                return json;
            }
            if names.is_empty() {
                return serde_json::json!({ "results": [] }).to_string();
            }
            let pool = entry.storage_pool().clone();
            let root = entry.local_root().to_owned();
            let glob = p.path_glob.clone();
            let language = p.language.clone();
            let bsl = entry.language.as_deref() == Some("bsl");
            let processor = entry.processor.clone();
            let rows = tools::mass_map(&pool, names, move |st, nm| {
                tools::get_function_with(
                    st,
                    &root,
                    nm,
                    glob.clone(),
                    language.as_deref(),
                    bsl,
                    processor.as_deref(),
                )
            })
            .await;
            return mass_rows_to_results(rows);
        }
        match p.name {
            Some(nm) => {
                tools::get_function(&entry, nm, p.path_glob, p.language, p.offset.unwrap_or(0))
                    .await
            }
            None => serde_json::json!({
                "error": "missing parameter: передайте 'name' — точное имя символа (строка)"
            })
            .to_string(),
        }
    }

    #[tool(
        description = "Тело класса/структуры по ТОЧНОМУ имени (с исходником). НЕуникальное имя (совпадений > порога) → тела опускаются, локации + hint, уточните path_glob. Навигация без тел — find_symbol; поиск по словам — search_class. Возвращает JSON-массив ClassRecord (или локации при множестве). МАССОВЫЙ РЕЖИМ ('names'): батчи список ТОЛЬКО когда точно нужны тела ВСЕХ этих классов и результат одного не отменит надобность в остальных (например, правишь их все). Если ОТБИРАЕШЬ, какие из кандидатов релевантны, — НЕ батчи, бери по одному с остановкой по ходу. Сомневаешься — по одному. Ответ на батч — {results:[...]} в порядке запроса."
    )]
    async fn get_class(&self, Parameters(p): Parameters<MultiNameParams>) -> String {
        let p = p.normalize_path_alias();
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "get_class",
                &p,
            )
            .await;
        }
        if let Some(names) = p.names {
            // Массовый режим — конкуррентно, зеркало get_function (см. выше).
            if let Some(json) = tools::check_path_status_text(&entry).await {
                return json;
            }
            if names.is_empty() {
                return serde_json::json!({ "results": [] }).to_string();
            }
            let pool = entry.storage_pool().clone();
            let glob = p.path_glob.clone();
            let language = p.language.clone();
            let bsl = entry.language.as_deref() == Some("bsl");
            let rows = tools::mass_map(&pool, names, move |st, nm| {
                tools::get_class_with(st, nm, glob.clone(), language.as_deref(), bsl)
            })
            .await;
            return mass_rows_to_results(rows);
        }
        match p.name {
            Some(nm) => {
                tools::get_class(&entry, nm, p.path_glob, p.language, p.offset.unwrap_or(0)).await
            }
            None => serde_json::json!({
                "error": "missing parameter: передайте 'name' — точное имя символа (строка)"
            })
            .to_string(),
        }
    }

    #[tool(
        description = "Кто вызывает функцию. path_glob отбирает файлы вызывающих. В BSL callee_path_glob отбирает файлы определений по графу (function_name без модуля), включая вызовы через переменную. С этим фильтром видны только прямые вызовы с подтверждённым адресом; в пустом ответе callee_path_found=false — glob не отобрал ни одного определения (их пути — в definitions). Без него одноимённые определения дают общий список с ambiguous_name, после кода идут декларативные привязки (kind); callback_registration — место, где имя процедуры передано в ОписаниеОповещения или ПодключитьОбработчикОжидания. limit по умолчанию 200, при усечении возвращаются truncated, total и limit."
    )]
    async fn get_callers(&self, Parameters(p): Parameters<CallerParams>) -> String {
        let entry = match self.resolve_repo(&p.function.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "get_callers",
                &p,
            )
            .await;
        }
        tools::get_callers(&entry, p).await
    }

    #[tool(
        description = "Что вызывает данная функция (callees) — весь список за ОДИН вызов. В каждой записи уже есть caller, callee, line, path файла с вызовом, а для однозначных имён ещё и callee_path/callee_line — место, где вызываемая процедура ОПРЕДЕЛЕНА. У ПродолжитьВызов в перехватчике &Вместо это исходный метод, его имя в override_target. Искать каждое вызываемое имя отдельным find_symbol/get_function НЕ нужно; если callee_path нет, значит имя носят несколько процедур — тогда спрашивай их одним grep_code с перечислением через | , а не по вызову на имя. limit — cap (default 200); при обрезке {truncated,total,limit}. Цепочка до конкретной функции — find_path, дерево на несколько уровней — get_call_tree. path_glob — фильтр по пути файла-источника вызова; если имя делят несколько функций, в ответе есть `ambiguous_name` с их определениями."
    )]
    async fn get_callees(&self, Parameters(p): Parameters<FunctionNameParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "get_callees",
                &p,
            )
            .await;
        }
        tools::get_callees(
            &entry,
            p.function_name,
            p.language,
            page::Window::new(p.limit, p.offset),
            p.path_glob,
        )
        .await
    }

    #[tool(
        description = "Цепочка вызовов между двумя функциями за ОДИН вызов. Бери его на вопросы вида «есть ли путь от A до B», «как из A попадают в B», «через что A вызывает B»: кратчайший путь по графу ищет сервер. НЕ восстанавливай цепочку вручную — обход через get_callers/get_callees по одному узлу и чтение тел стоит десятки вызовов и даёт тот же ответ. Параметры: from, to — имена функций либо `путь::имя`, чтобы взять одну из одноимённых; max_depth по умолчанию 5, [1..10]. Универсальный, любой язык. Возвращает {from,to,found,path:[{caller,callee,line,path,callee_path}],from_found,to_found}. from_found/to_found=false — имени нет ни среди объявленных функций, ни в графе вызовов: обход не выполняется, увеличение max_depth не поможет. Пути нет — ответ различает «дошли до потолка» и «подграф исчерпан». Одноимённые функции разных файлов различаются. У языков, где получатель вызова не записан (`db.save()` и `save()` — одно имя), сначала ищется путь по однозначным вызовам; если есть только путь через неоднозначное имя, ответ содержит `ambiguous_names`, и его надо проверить. Для 1С вид вызова (событие формы, подписка, перехват) показывает find_path_bsl."
    )]
    async fn find_path(&self, Parameters(p): Parameters<FindPathParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "find_path",
                &p,
            )
            .await;
        }
        tools::find_path(&entry, p.from, p.to, p.max_depth, p.language).await
    }

    #[tool(
        description = "Дерево вызовов на НЕСКОЛЬКО уровней за ОДИН вызов. Бери его на вопросы вида «кто вызывает того, кто вызывает X», «цепочка вызовов вверх/вниз», «дерево вызовов на N уровней»: обход по уровням делает сервер. НЕ собирай такое дерево вручную — перебор узлов через get_callers/get_callees/grep_code/find_symbol стоит десятки лишних вызовов и даёт тот же ответ. Параметры: root — имя функции; direction: callers/up (кто вызывает root — для вопросов «кто выше по цепочке») либо callees/down (что вызывает сам root, по умолчанию); max_depth (синоним depth) по умолчанию 3, [1..10]; max_nodes cap (default 200). Для 1С обход ВВЕРХ добавляет платформенные точки входа, которых нет в таблице calls: событие и команда формы, подписка на событие, перехват расширением, обработчик по соглашению об имени. Ветви одноимённых процедур 1С не смешиваются: каждая идёт по своему модулю, callee_path — файл определения, если он не в файле вызова. Вызов без подтверждённого адреса остаётся листом. Корень задаётся именем: если его носят несколько процедур, в ответе есть ambiguous_name. Большой ответ сокращается по размеру: дальние рёбра отбрасываются, поля tree нет, в ответе truncated, edges_total, edges_shown и hint — как сузить запрос. Универсальный, любой язык. Возвращает {root,direction,edges:[{caller,callee,line,depth,path,callee_path}],tree:{name,children}}."
    )]
    async fn get_call_tree(&self, Parameters(mut p): Parameters<CallTreeParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        // `depth` — алиас `max_depth` (см. CallTreeParams). Сводим ДО пересылки:
        // узел на прежней сборке алиаса не знает и обошёл бы дерево на дефолте.
        let max_depth = p.max_depth.or(p.depth);
        p.max_depth = max_depth;
        p.depth = None;
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "get_call_tree",
                &p,
            )
            .await;
        }
        let repo = p.repo;
        let options = tools::CallTreeOptions {
            root: p.root,
            direction: p.direction,
            max_depth,
            max_nodes: p.max_nodes,
            language: p.language,
            max_response_bytes: p.max_response_bytes,
            offset: p.offset.unwrap_or(0),
        };
        tools::get_call_tree(&entry, options, &repo).await
    }

    #[tool(
        description = "Навигация: ГДЕ определён символ по ТОЧНОМУ имени — локации функций/классов/переменных/импортов БЕЗ тел (как search_*). Тело конкретного — get_function/get_class. Возвращает {functions, classes, variables, imports} (облегчённые: имя/путь/строки/сигнатура). Голым именем зови ТОЛЬКО для уникального имени: если имя — стандартный обработчик объекта/набора записей или просто распространённое, вернутся сотни локаций (truncated) — для таких сразу задавай path_glob (фильтр по пути)."
    )]
    async fn find_symbol(&self, Parameters(p): Parameters<NameParams>) -> String {
        let p = p.normalize_path_alias();
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "find_symbol",
                &p,
            )
            .await;
        }
        tools::find_symbol(
            &entry,
            p.name,
            p.language,
            p.path_glob,
            page::Window::new(p.limit, p.offset),
        )
        .await
    }

    #[tool(
        description = "Импорты файла (path) или все места, где импортируют модуль (module), в указанном репо; path вместе с module — импорты этого модуля в одном файле. В каждой строке file_path, line, module, name, alias, kind. limit — cap (default 200); при обрезке {truncated,total,limit}."
    )]
    async fn get_imports(&self, Parameters(p): Parameters<ImportParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "get_imports",
                &p,
            )
            .await;
        }
        tools::get_imports(
            &entry,
            p.file_id,
            p.path,
            p.module,
            p.language,
            page::Window::new(p.limit, p.offset),
        )
        .await
    }

    #[tool(
        description = "Карта/оглавление файла БЕЗ тел функций/классов (безопасно на больших модулях): имена, сигнатуры (args/return_type), диапазоны строк, обрезанные docstring, импорты, переменные + functions_total/classes_total. Тело конкретной функции — get_function(name) или read_file(line_start,line_end). Возвращает JSON-объект."
    )]
    async fn get_file_summary(&self, Parameters(p): Parameters<FilePathParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "get_file_summary",
                &p,
            )
            .await;
        }
        tools::get_file_summary(
            &entry,
            p.path,
            p.list.unwrap_or(false),
            p.offset.unwrap_or(0),
        )
        .await
    }

    #[tool(
        description = "Статистика индекса. Если repo указан — для одного репо, иначе — массив по всем подключённым репо."
    )]
    async fn get_stats(&self, Parameters(p): Parameters<StatsParams>) -> String {
        // Если запрос адресован конкретному remote-репо — форвардим как обычно.
        if let Some(ref alias) = p.repo {
            let entry = self.repos.load().get(alias).cloned();
            let Some(entry) = entry else {
                return tools::format_unavailable(
                    crate::daemon_core::ipc::ToolUnavailable::UnknownRepo {
                        message: unknown_repo_message(alias, &self.repo_aliases()),
                    },
                );
            };
            if !entry.is_local {
                return crate::federation::dispatcher::dispatch_remote(
                    &self.clients,
                    &entry.ip,
                    entry.port,
                    "get_stats",
                    &p,
                )
                .await;
            }
            return tools::stats_for_entry(self, alias, &entry).await;
        }
        // Без repo — fan-out по всем (включая удалённые) реализуется в этапе 5.
        tools::get_stats(self, p.repo).await
    }

    #[tool(
        description = "FTS поиск по текстовым файлам (md, txt, yaml, toml) в указанном репо. path_glob — опциональный фильтр по пути. Возвращает JSON-массив [{path, snippet}]."
    )]
    async fn search_text(&self, Parameters(p): Parameters<SearchParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "search_text",
                &p,
            )
            .await;
        }
        tools::search_text(
            &entry,
            p.query,
            page::Window::new(p.limit, p.offset),
            p.language,
            p.path_glob,
        )
        .await
    }

    #[tool(
        description = "Поиск ТОЛЬКО в телах функций и классов (module-level код — объявления Перем, таблицы инициализации/маршрутизации, константы и строковые литералы ВНЕ процедур — НЕ виден; для поиска по всему файлу бери grep_code). Плюс grep_body в том, что показывает, в какой ИМЕННО функции/классе найден паттерн. pattern — буквальная подстрока без учёта регистра (кириллица тоже; `%` и `_` — обычные символы), regex — регулярное выражение; query — алиас regex; приоритет непустых критериев pattern → regex → query, конфликт виден в search_param_conflict. path_glob (синоним glob=) — фильтр по пути (SQL pushdown; альтернативы `{a,b}` поддерживаются). context_lines — N строк до/после совпадения. limit — число находок (default 30); при обрезке truncated=true. Возвращает {files: {\"<path>\": [\"<name> (<kind>) L<start>-<end>: <строки>(+N)\", …]}, shown, limit, truncated} — по одной строке-локатору на функцию/класс; контекст (context_lines>0) дописан строками \"N: текст\"."
    )]
    async fn grep_body(&self, Parameters(mut p): Parameters<GrepBodyParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        // `glob` — алиас `path_glob` (issue #22): сводим ДО пересылки, узел на
        // прежней сборке алиаса не знает и вернул бы выдачу без отбора.
        let path_glob = path_glob_from_params(p.path_glob.clone(), p.glob.clone());
        p.path_glob = path_glob.clone();
        p.glob = None;
        // Критерий тоже сводим до пересылки: узел прежней сборки искал бы строки
        // выражением, а тела — подстрокой (#239).
        let (pattern, regex) =
            grep_body_criterion(p.pattern.take(), p.regex.take(), p.query.take());
        p.pattern = pattern.clone();
        p.regex = regex.clone();
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "grep_body",
                &p,
            )
            .await;
        }
        if pattern.is_none() && regex.is_none() {
            return "{\"error\": \"grep_body: укажите pattern= (подстрока) или regex= (regexp). Для кода вне тел функций — grep_code(regex=…); по xml/md/yaml — grep_text(regex=…).\"}".to_string();
        }
        tools::grep_body(
            &entry,
            pattern,
            regex,
            p.language,
            page::Window::new(p.limit, p.offset),
            path_glob,
            p.context_lines,
        )
        .await
    }

    #[tool(
        description = "Метаданные файла из индекса: existence, размер, mtime, lines_total, language, category. Чистая выборка из таблицы files (быстро). ОБЯЗАТЕЛЬНЫ оба параметра: repo (алиас репозитория, список — get_stats) и path."
    )]
    async fn stat_file(&self, Parameters(p): Parameters<StatFileParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "stat_file",
                &p,
            )
            .await;
        }
        tools::stat_file(&entry, p.path).await
    }

    #[tool(
        description = "Список файлов в индексе с фильтрами. pattern — glob по пути (`**/*.py`; альтернативы `{a,b}`: `**/*.{rs,toml}`), path_prefix — префикс (`src/auth/`), language — язык. Алиасы: glob и path_glob для pattern, path для path_prefix. Возвращает JSON-массив строк \"<path> | <lang> | <N> lines | <size>\" (mtime — в _meta.file_mtimes). limit — максимум файлов в ответе (default 500); если подходящих файлов больше, ответ несёт {truncated, total, shown, limit}, где total — сколько их всего."
    )]
    async fn list_files(&self, Parameters(p): Parameters<ListFilesParams>) -> String {
        let p = p.normalize_pattern_alias();
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "list_files",
                &p,
            )
            .await;
        }
        tools::list_files(
            &entry,
            p.pattern,
            p.path_prefix,
            p.language,
            page::Window::new(p.limit, p.offset),
        )
        .await
    }

    #[tool(
        description = "Прочитать содержимое файла из индекса. ОБЯЗАТЕЛЬНЫ оба параметра: repo (алиас репозитория, список — get_stats) и path. Отдаёт реальный content и для text-файлов (yaml/md/json/toml/xml/sh и др.), и для code-файлов (zstd-decode из file_contents, Phase 2 v0.8.0+); поле category в ответе — \"text\" или \"code\". Oversize code-файлы (> max_code_file_size_bytes) возвращают oversize=true и пустой content (их читать через get_function/grep_body/grep_code). line_start/line_end (синонимы start_line/end_line) — 1-based, inclusive. Без диапазона — до 32 КиБ содержимого. При обрезке указаны truncated=true и подсказка о диапазоне. Явный диапазон — до 5000 строк / 500 КиБ, hard-cap 2 МиБ."
    )]
    async fn read_file(&self, Parameters(mut p): Parameters<ReadFileParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        // Ключи диапазона сводим ДО пересылки: узел может быть на сборке, где
        // алиасов `start_line`/`end_line` ещё нет, и при разборе они бы
        // потерялись — вместо строк 1-5 пришёл бы файл целиком (issue #22).
        let (line_start, line_end) =
            read_range_from_params(p.line_start, p.line_end, p.start_line, p.end_line);
        p.line_start = line_start;
        p.line_end = line_end;
        p.start_line = None;
        p.end_line = None;
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "read_file",
                &p,
            )
            .await;
        }
        tools::read_file(&entry, p.path, line_start, line_end).await
    }

    #[tool(
        description = "Regex-поиск по содержимому text-файлов (параметр regex=, синоним query=; pattern= — буквальная подстрока без учёта регистра, как в grep_body); приоритет непустых критериев regex → query → pattern, конфликт виден в search_param_conflict. path_glob (синоним glob=) ИЛИ language обязательно желателен (full-scan по всем text-файлам — дорого); альтернативы `{a,b}` в path_glob поддерживаются. context_lines — N строк до/после. limit — число находок (default 30 при full-scan); при обрезке truncated=true. Возвращает {files: {\"<path>\": [\"N: content\", …]}, shown, limit, truncated} — строки \"номер: содержимое\"; контекст (context_lines>0) влит в тот же массив, отсортирован по номеру строки."
    )]
    async fn grep_text(&self, Parameters(mut p): Parameters<GrepTextParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        // `query` — алиас для `regex`, `pattern` — буквальная подстрока
        // (частая путаница моделей: имя переносится от grep_body/list_files).
        let regex = match grep_regex_from_params(p.regex.clone(), p.query.clone(), p.pattern.clone()) {
            Some(r) => r,
            None => return "{\"error\": \"grep_text: укажите regex= (синтаксис crate regex) либо pattern= (буквальная подстрока). Для кода .bsl/.py/.rs — grep_code; для тел функций — grep_body.\"}".to_string(),
        };
        // `glob` — алиас `path_glob` (issue #22): ключ отбрасывался молча, и
        // выдача без отбора выглядела исправной.
        let path_glob = path_glob_from_params(p.path_glob.clone(), p.glob.clone());
        if !entry.is_local {
            // Ключи сводим ДО пересылки: узел может быть на прежней сборке, где
            // поля `pattern` ещё нет, и при разборе оно бы потерялось.
            p.regex = Some(regex);
            p.query = None;
            p.pattern = None;
            p.path_glob = path_glob.clone();
            p.glob = None;
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "grep_text",
                &p,
            )
            .await;
        }
        tools::grep_text(
            &entry,
            regex,
            path_glob,
            p.language,
            page::Window::new(p.limit, p.offset),
            p.context_lines,
        )
        .await
    }

    #[tool(
        description = "Regex-поиск по ПОЛНОМУ тексту code-файлов (Phase 2, v0.8.0; параметр regex=, синоним query=; pattern= — буквальная подстрока без учёта регистра, как в grep_body); приоритет непустых критериев regex → query → pattern, конфликт виден в search_param_conflict: ищет по ВСЕМУ файлу — и module-level (объявления Перем, таблицы маршрутизации/инициализации, константы, строковые литералы, комментарии, импорты), И внутри тел функций/классов. Это НАДмножество grep_body по покрытию текста. Для поиска ВСЕХ вхождений имени/строки где угодно в файле (например имя веб-сервиса в таблице маршрутизации + его же использование в теле) — бери grep_code, НЕ grep_body (тот видит только тела и пропустит module-level). grep_body — когда нужно узнать, в какой ИМЕННО функции/процедуре встречается паттерн. Источник — таблица file_contents (zstd). path_glob (синоним glob=) ИЛИ language обязательно желателен (full-scan дорогой из-за zstd-decode каждого файла); альтернативы `{a,b}` в path_glob поддерживаются. Файлы oversize=true пропускаются. limit — число совпадений (default 30); при обрезке truncated=true (дошлите больший limit). Возвращает {files: {\"<path>\": [\"N: content\", …]}, shown, limit, truncated} — строки \"номер: содержимое\"; контекст (context_lines>0) влит в тот же массив, отсортирован по номеру строки."
    )]
    async fn grep_code(&self, Parameters(mut p): Parameters<GrepCodeParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        // `query` — алиас для `regex`, `pattern` — буквальная подстрока
        // (частая путаница моделей: имя переносится от grep_body/list_files).
        let regex = match grep_regex_from_params(p.regex.clone(), p.query.clone(), p.pattern.clone()) {
            Some(r) => r,
            None => return "{\"error\": \"grep_code: укажите regex= (синтаксис crate regex) либо pattern= (буквальная подстрока). Для тел функций/классов — grep_body; для xml/md/yaml — grep_text.\"}".to_string(),
        };
        // `glob` — алиас `path_glob` (issue #22): ключ отбрасывался молча, и
        // выдача без отбора выглядела исправной.
        let path_glob = path_glob_from_params(p.path_glob.clone(), p.glob.clone());
        // Подсказку про `pattern=` считаем ДО любых веток: при пересылке на
        // удалённый узел ключ `pattern` сводится в `regex`, и тамошняя сторона
        // восстановить причину уже не может (issue #23).
        let pattern_hint = grep_pattern_meta_hint(&p);
        if !entry.is_local {
            // Ключи сводим ДО пересылки: узел может быть на прежней сборке, где
            // поля `pattern` ещё нет, и при разборе оно бы потерялось.
            p.regex = Some(regex);
            p.query = None;
            p.pattern = None;
            p.path_glob = path_glob.clone();
            p.glob = None;
            let body = crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "grep_code",
                &p,
            )
            .await;
            // Пустую выдачу удалённого узла дополняем подсказкой здесь: у него
            // нет исходного ключа поиска, а значит и причины пустоты.
            return inject_empty_grep_hint(body, pattern_hint);
        }
        tools::grep_code(
            &entry,
            regex,
            path_glob,
            p.language,
            page::Window::new(p.limit, p.offset),
            p.context_lines,
            pattern_hint,
        )
        .await
    }

    #[tool(
        description = "История git-коммитов репозитория. ОБЯЗАТЕЛЕН repo (git-слой включается git = true в daemon.toml). rev — хеш/ветка/тег/локальная дата (YYYY-MM-DD, YYYY-MM-DD HH:MM, YYYY-MM-DDTHH:MM), по умолчанию HEAD; tz — смещение для дат (`+03:00` или `UTC`), по умолчанию локальный пояс. path — буквальный путь от корня индекса. limit — максимум коммитов (default 20), total считается по всей подходящей истории. Возвращает {rev: {input,resolved_hash,hash,date,subject,resolved_as,timezone,resolved_at}, commits:[{hash,short,date,author,subject}], shown,total,limit,truncated,hint?}."
    )]
    async fn git_log(&self, Parameters(p): Parameters<GitLogParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "git_log",
                &p,
            )
            .await;
        }
        git_tools::git_log(&entry, p).await
    }

    #[tool(
        description = "Изменённые git-файлы между двумя снимками (from/to — ревизия или локальная дата; to по умолчанию HEAD, без from диапазон пуст; tz — смещение для дат, по умолчанию локальный пояс). path_glob — glob по индексному пути, у переименованного файла — по новому или старому. limit — максимум файлов (default 200). Возвращает статусы (A/M/D/R/C, T считается M), insertions/deletions (бинарные — 0 и binary=true), old_path для переименований, files_changed и суммы после фильтра до обрезки, empty_range для совпавших хешей, truncated и hint при обрезке."
    )]
    async fn git_changed_files(&self, Parameters(p): Parameters<GitChangedFilesParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "git_changed_files",
                &p,
            )
            .await;
        }
        git_tools::git_changed_files(&entry, p).await
    }

    #[tool(
        description = "Изменённые процедуры и функции между двумя снимками git (from/to — ревизия или локальная дата; to по умолчанию HEAD, без from диапазон пуст; tz — смещение для дат). Строки diff сопоставляются с объявлениями обеих сторон, разобранными из ревизий from и to: change = added | deleted | modified, строки новой (line_start/line_end) и старой (old_line_start/old_line_end) стороны, old_path у переименованного файла. Переименование процедуры видно как deleted + added; одноимённые процедуры разных модулей различаются по path. changes_outside_functions — ханки вне объявлений, files_skipped — файлы без разборщика или с двоичным содержимым. path_glob — glob по индексному пути, у переименованного файла — по новому или старому; limit — максимум процедур (default 100); разбираются первые 300 изменённых файлов, остальное отмечает files_truncated. include_entry_points=true (1С) добавляет entry_points: ограниченный обход вверх (max_depth, default 3, максимум 6) по прямым вызовам с подтверждённым адресом текущего индекса до привязок платформы (события и команды форм, подписки, обработчики по соглашению); признаки depth_exhausted, nodes_capped, starts_truncated (стартовых процедур больше 100), incomplete, unconfirmed_bindings. Динамические вызовы в графе не видны: отсутствие пути не доказывает недостижимость."
    )]
    async fn git_changed_functions(
        &self,
        Parameters(p): Parameters<GitChangedFunctionsParams>,
    ) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "git_changed_functions",
                &p,
            )
            .await;
        }
        git_tools::git_changed_functions(&entry, p).await
    }

    #[tool(
        description = "Изменения git, сгруппированные по объектам метаданных 1С. from/to — ревизия или локальная дата (to по умолчанию HEAD), limit — максимум объектов (default 100), include_files — отдавать пути внутри объектов (default false). Объект берётся из metadata_modules (code_path от корня индекса, записи под REPO_DEFAULT), иначе разбирается раскладка base/<Категория>/<Имя>/…, extensions/<Имя>/… и External/<Имя>/…; неизвестные пути — ungrouped. meta_type выводится из известной категории (для metadata_modules — по первой части имени, у модулей форм это тип владельца). tz — смещение для дат, по умолчанию локальный пояс. renamed_from — прежние имена объекта, если его файлы переименованы. totals и objects_total всегда полные; paths помечаются paths_truncated."
    )]
    async fn git_changes_by_object(
        &self,
        Parameters(p): Parameters<GitChangesByObjectParams>,
    ) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "git_changes_by_object",
                &p,
            )
            .await;
        }
        git_tools::git_changes_by_object(&entry, p).await
    }

    #[tool(
        description = "Unified diff одного файла между двумя снимками. ОБЯЗАТЕЛЕН буквальный path от корня индекса (from/to — ревизия или локальная дата, to по умолчанию HEAD; tz — смещение для дат, по умолчанию локальный пояс). context_lines — контекст (default 3), max_chars — предел патча (default 20000). Возвращает status, insertions, deletions, patch; переименованный файл можно спросить по старому и новому пути: в патч входят обе стороны, имена — в old_path и new_path; бинарное содержимое не декодируется (binary=true, patch пуст). Отсутствующий в обоих снимках путь — ошибка, неизменённый — пустой patch и status=unchanged."
    )]
    async fn git_diff(&self, Parameters(p): Parameters<GitDiffParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "git_diff",
                &p,
            )
            .await;
        }
        git_tools::git_diff(&entry, p).await
    }

    #[tool(
        description = "Историческое содержимое файла из git (show <rev>:<path>). ОБЯЗАТЕЛЕН буквальный path от корня индекса; rev — хеш/ветка/тег/локальная дата (по умолчанию HEAD); tz — смещение для дат, по умолчанию локальный пояс. Диапазон строк line_start/line_end — 1-based inclusive; lines_total считается по файлу до диапазона и обрезки. max_chars — предел содержимого (default 20000). Каталог, отсутствующий путь и бинарное/недекодируемое содержимое — структурированная ошибка; при обрезке truncated=true и hint."
    )]
    async fn git_show_file(&self, Parameters(p): Parameters<GitShowFileParams>) -> String {
        let entry = match self.resolve_repo(&p.repo) {
            Ok(e) => e,
            Err(j) => return j,
        };
        if !entry.is_local {
            return crate::federation::dispatcher::dispatch_remote(
                &self.clients,
                &entry.ip,
                entry.port,
                "git_show_file",
                &p,
            )
            .await;
        }
        git_tools::git_show_file(&entry, p).await
    }

    #[tool(
        description = "Проверка живости MCP-сервера и демона индексации. brief=true возвращает компактную сводку, по умолчанию — подробности по всем репо."
    )]
    async fn health(&self, Parameters(p): Parameters<HealthParams>) -> String {
        tools::health(self, p.brief).await
    }
}

// Реализация ServerHandler без `#[tool_handler]`-макроса. Макрос
// собирал `list_tools`/`call_tool`/`get_tool` строго через `tool_router`,
// а нам нужно ещё подмешать extension-tools от активных
// `LanguageProcessor`-ов. Поэтому пишем три метода руками, делегируя
// core-tools в `tool_router`, а extension — в свой Vec.

/// Инструменты, которые НЕ кэшируем: `health` (liveness), `get_stats`
/// (federation-опрос живости remote-нод — ответ должен быть свежим) и
/// `stat_file`.
///
/// `stat_file` добавлен в 0.49.4 (M-7): он и задуман некэшируемым — отдаёт
/// размер, mtime и признак oversize, то есть ровно то, что меняется первым, —
/// и потому единственный из инструментов намеренно не заворачивается в `_meta`.
/// Но в списке его не было, а без `_meta` у ответа нет зависимых файлов, значит
/// точечная инвалидация до него не достаёт: устаревшие метаданные файла жили
/// весь срок хранения записи.
fn is_cacheable_tool(tool: &str) -> bool {
    !matches!(
        tool,
        "health"
            | "get_stats"
            | "stat_file"
            // Эти инструменты сравнивают mtime индекса с диском на момент вызова.
            | "get_function"
            | "get_object_structure"
            | "get_object_profile"
            | "git_log"
            | "git_changed_files"
            | "git_changed_functions"
            | "git_changes_by_object"
            | "git_diff"
            | "git_show_file"
    )
}

/// Срок хранения ответа, у которого НЕТ зависимых файлов (M-7).
///
/// Точечная инвалидация вытесняет записи через обратный индекс `файл → ключи`.
/// Ответ, не связанный ни с одним файлом (пустой результат поиска, обход графа
/// вызовов), в этот индекс не попадает и обычным путём не вытесняется вообще —
/// он доживает до конца базового срока (час). Практическое последствие:
/// «ничего не найдено» продолжает отдаваться после того, как данные появились.
/// Такие ответы дёшевы в пересчёте, поэтому храним их недолго.
const DEPLESS_TTL: std::time::Duration = std::time::Duration::from_secs(15);
/// Ответ по стольким файлам считается зависящим от всего репозитория. Имена файлов в нём
/// и в обратном индексе кэша занимали бы десятки мегабайт на один вопрос.
const MAX_TRACKED_FILES: usize = 512;

/// Статусы служебных отказов `ToolUnavailable`. Отдаются как ОБЫЧНАЯ успешная
/// строка (в теле ответа), поэтому по `is_error` их не отличить.
const TRANSIENT_STATUSES: [&str; 6] = [
    "not_started",
    "indexing",
    "error",
    "daemon_offline",
    "unknown_repo",
    "federation_error",
];

/// Достать содержательную часть ответа из сериализованного `CallToolResult`.
/// Формы те же три, что у `extract_meta_obj`: вложенный JSON в `content[*].text`,
/// `structuredContent`, плоский объект верхнего уровня.
fn extract_inner_value(payload: &str) -> Option<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_str(payload).ok()?;
    if let Some(arr) = v.get("content").and_then(|c| c.as_array()) {
        for item in arr {
            if let Some(t) = item.get("text").and_then(|t| t.as_str()) {
                if let Ok(inner) = serde_json::from_str::<serde_json::Value>(t) {
                    return Some(inner);
                }
            }
        }
    }
    if let Some(sc) = v.get("structuredContent") {
        return Some(sc.clone());
    }
    Some(v)
}

/// Ответ — служебный отказ, а не данные? (M-7)
///
/// Сюда попадают `ToolUnavailable` («демон недоступен», «идёт индексация», «путь
/// не отслеживается», «неизвестный репозиторий») и ответы вида `{"error": …}`
/// («файл не найден», ошибка разбора образца пути). Все они возвращаются
/// успешным результатом, поэтому проверка `is_error` их пропускает, а зависимых
/// файлов у них нет — точечная инвалидация бессильна. Кэшировать нельзя: демон
/// поднялся минуту назад, а клиент до конца срока хранения получает отказ.
fn is_transient_failure(inner: &serde_json::Value) -> bool {
    if inner.get("error").is_some() {
        return true;
    }
    match inner.get("status").and_then(|s| s.as_str()) {
        Some(s) => TRANSIENT_STATUSES.contains(&s),
        None => false,
    }
}

/// Успешный по протоколу ответ, который по содержанию служебный отказ
/// (см. [`is_transient_failure`]). Разбирается только первый JSON-блок.
fn is_service_refusal(response: &CallToolResult) -> bool {
    if let Some(value) = &response.structured_content {
        return is_transient_failure(value);
    }
    response
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text(text) => serde_json::from_str::<serde_json::Value>(&text.text).ok(),
            _ => None,
        })
        .is_some_and(|value| is_transient_failure(&value))
}

/// Снять служебное поле `_meta` из сериализованного `CallToolResult` перед
/// отдачей клиенту — зеркало `strip_meta` прокси mcp-cache-ci. `_meta`
/// (`dependent_files` / `file_mtimes`) — служебный канал serve↔демон: deps шли
/// бы в reverse-index, mtimes — в write-triggered ревалидацию. К моменту выдачи
/// инвалидация уже отработала по scope (repo), клиенту (модели) поле не нужно и
/// только раздувает контекст. Три формы: MCP `content[*].text` (вложенный JSON),
/// top-level `{result,_meta}` (non-MCP), `structuredContent._meta` (structured
/// output extension-tools — ловилось на живом `get_object_structure`).
/// Возвращает `(payload, changed)`; при любой неожиданности payload не меняется.
fn strip_meta(payload: &str) -> (String, bool) {
    let mut v: serde_json::Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(_) => return (payload.to_string(), false),
    };
    let mut changed = false;
    let is_mcp = v.get("content").map(|c| c.is_array()).unwrap_or(false);
    if is_mcp {
        // Наш `_meta` лежит во вложенном JSON `content[*].text`; top-level `_meta`
        // (поле протокола rmcp) не трогаем.
        if let Some(content) = v.get_mut("content").and_then(|c| c.as_array_mut()) {
            for item in content.iter_mut() {
                let text = match item.get("text").and_then(|t| t.as_str()) {
                    Some(t) => t.to_string(),
                    None => continue,
                };
                let mut inner: serde_json::Value = match serde_json::from_str(&text) {
                    Ok(iv) => iv,
                    Err(_) => continue,
                };
                let removed = inner
                    .as_object_mut()
                    .map(|o| o.remove("_meta").is_some())
                    .unwrap_or(false);
                if removed {
                    if let Ok(reser) = serde_json::to_string(&inner) {
                        item["text"] = serde_json::Value::String(reser);
                        changed = true;
                    }
                }
            }
        }
    } else if let Some(obj) = v.as_object_mut() {
        // Top-level форма (non-MCP бэкенд): `_meta` рядом с `result`.
        if obj.remove("_meta").is_some() {
            changed = true;
        }
    }
    // structuredContent (rmcp structured output) — extension-tools serve кладут
    // `{_meta, result}` ещё и сюда, дублируя content[*].text.
    if let Some(sc) = v
        .get_mut("structuredContent")
        .and_then(|s| s.as_object_mut())
    {
        if sc.remove("_meta").is_some() {
            changed = true;
        }
    }
    if changed {
        (
            serde_json::to_string(&v).unwrap_or_else(|_| payload.to_string()),
            true,
        )
    } else {
        (payload.to_string(), false)
    }
}

/// Достать `_meta`-объект из сериализованного `CallToolResult`. Три формы (как
/// в `strip_meta`): вложенный JSON в `content[*].text`, `structuredContent._meta`,
/// top-level `_meta`. `None`, если `_meta` нет. Парсинг — БЕЗ удержания локов кэша.
fn extract_meta_obj(payload: &str) -> Option<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_str(payload).ok()?;
    if v.get("content").map(|c| c.is_array()).unwrap_or(false) {
        if let Some(arr) = v.get("content").and_then(|c| c.as_array()) {
            for item in arr {
                if let Some(t) = item.get("text").and_then(|t| t.as_str()) {
                    if let Ok(inner) = serde_json::from_str::<serde_json::Value>(t) {
                        if let Some(m) = inner.get("_meta") {
                            return Some(m.clone());
                        }
                    }
                }
            }
        }
    }
    if let Some(m) = v.get("structuredContent").and_then(|s| s.get("_meta")) {
        return Some(m.clone());
    }
    v.get("_meta").cloned()
}

/// Имена файлов-источников ответа из `_meta.dependent_files` (для обратного
/// индекса per-file инвалидации).
fn meta_dependent_files(meta: &serde_json::Value) -> Vec<String> {
    meta.get("dependent_files")
        .and_then(|d| d.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Область сессионного отсева для ответа одного репозитория.
///
/// Строки `bsl_sql` позиционные и без запроса ничего не значат: `[1]` от двух
/// разных `COUNT(*)` — два разных факта. Поэтому запрос и параметры входят в
/// область. `limit` и `offset` не входят: это тот же запрос.
fn delivery_scope<'a>(
    scope: &'a str,
    call: Option<&(String, serde_json::Map<String, serde_json::Value>)>,
) -> std::borrow::Cow<'a, str> {
    match call {
        Some((tool, args)) if tool == "bsl_sql" => {
            let query = serde_json::json!([
                args.get("sql"),
                args.get("params"),
                args.get("normalize_object_literals"),
            ]);
            format!("{scope}|{query}").into()
        }
        _ => scope.into(),
    }
}

/// Диагностика неизвестных и проигнорированных ключей аргументов (#22, #34).
///
/// Сервер такие ключи не применяет (serde отбрасывает их молча), но и не
/// отбивает вызов: ответ получает поля `unknown_params` и
/// `unknown_params_note`, чтобы «отбор не сработал» было видно из самого
/// ответа, а не выяснялось чтением схемы инструмента.
#[derive(Debug, Clone, Default)]
struct ParamDiagnostics {
    /// Имена нераспознанных ключей (отсортированы).
    names: Vec<String>,
    /// Ключи, которые инструмент принимает (отсортированы): называем их в
    /// примечании, чтобы вызов можно было исправить, не заглядывая в схему.
    allowed: Vec<String>,
    /// Конфликт известных ключей поиска, вычисленный до нормализации (issue #34).
    search_conflict: Option<serde_json::Value>,
    /// Подсказка о языке, которого в репозитории нет.
    unknown_language: Option<String>,
    /// Пустые параметры: действуют как не переданные.
    blank: Vec<String>,
    /// Параметры, которые перебил другой или без пары не действуют, и почему.
    not_applied: Vec<(String, String)>,
    /// Инструмент и аргументы вызова: из них собирается вызов следующей страницы.
    call: Option<(String, serde_json::Map<String, serde_json::Value>)>,
    /// Репозиторий лежит на другом узле.
    remote: bool,
}

impl ParamDiagnostics {
    /// Запомнить вызов для `page.next_call`. Ключей, которых инструмент не знает,
    /// в нём быть не должно: на ответ они не влияют, а предупреждение повторяли бы.
    fn remember_call(&mut self, tool: &str, mut args: serde_json::Map<String, serde_json::Value>) {
        args.retain(|key, _| !self.names.contains(key));
        self.call = Some((tool.to_string(), args));
    }

    fn allowed_note(&self) -> String {
        if self.allowed.is_empty() {
            "Инструмент не принимает параметров.".to_string()
        } else {
            format!(
                "Допустимые ключи этого инструмента: {}.",
                self.allowed.join(", ")
            )
        }
    }

    fn annotate_argument_error(&self, mut result: CallToolResult) -> CallToolResult {
        if self.names.is_empty() || result.structured_content.is_some() {
            return result;
        }
        // rmcp преобразует ошибки десериализации в tool result с isError.
        let [ContentBlock::Text(error)] = result.content.as_mut_slice() else {
            return result;
        };
        let Some(reason) = error
            .text
            .strip_prefix("failed to deserialize parameters: ")
        else {
            return result;
        };
        let missing = reason
            .strip_prefix("missing field `")
            .and_then(|field| field.split_once('`'))
            .map(|(field, _)| field)
            .filter(|field| self.allowed.iter().any(|key| key == field));
        let suggestions: BTreeMap<&str, &str> = missing
            .into_iter()
            .flat_map(|field| {
                self.names
                    .iter()
                    .filter(move |key| key.split('_').any(|part| part == field))
                    .map(move |key| (key.as_str(), field))
            })
            .collect();
        let note = format!(
            "Ключ(и) не распознаны сервером: {}. {}",
            self.names.join(", "),
            self.allowed_note(),
        );
        let mut message = format!("{}. {}", error.text, note);
        for (key, field) in &suggestions {
            message.push_str(&format!(" Используйте `{field}` вместо `{key}`."));
        }
        let mut data = serde_json::json!({
            "error": message,
            "unknown_params": self.names,
            "unknown_params_note": note,
            "allowed_params": self.allowed,
        });
        if !suggestions.is_empty() {
            data["did_you_mean"] = serde_json::json!(suggestions);
        }
        error.text = message;
        result.structured_content = Some(data);
        result
    }
}

/// Показать фактически выбранный ключ полнотекстовых grep до нормализации.
/// Пустые строки пропускаются; приоритет совпадает с grep_regex_from_params.
fn grep_search_conflict(
    tool: &str,
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Value> {
    let keys = match tool {
        "grep_code" | "grep_text" => ["regex", "query", "pattern"],
        "grep_body" => ["pattern", "regex", "query"],
        _ => return None,
    };
    // Неверные типы отвергает обычный разбор аргументов, а не диагностика.
    if keys.iter().any(|key| {
        arguments
            .get(*key)
            .is_some_and(|v| !v.is_null() && !v.is_string())
    }) {
        return None;
    }
    let mut supplied = keys.into_iter().filter_map(|key| {
        let value = arguments.get(key)?.as_str()?;
        (!value.trim().is_empty()).then_some((key, value))
    });
    let (used_key, used_value) = supplied.next()?;
    let ignored: Vec<_> = supplied.collect();
    if ignored.is_empty() {
        return None;
    }
    // Не удваивать произвольно большие входные строки в служебном ответе.
    let describe = |key: &str, value: &str| {
        let preview: String = value.chars().take(256).collect();
        serde_json::json!({
            "key": key, "value": preview, "value_truncated": preview.len() < value.len(),
        })
    };
    Some(serde_json::json!({
        "used": describe(used_key, used_value),
        "ignored": ignored.iter().map(|(key, value)| describe(key, value)).collect::<Vec<_>>(),
        "note": format!(
            "Одновременно заданы ключи поиска. Использован {}=; проигнорированы: {}. Передайте один ключ поиска.",
            used_key, ignored.iter().map(|(key, _)| *key).collect::<Vec<_>>().join(", "),
        ),
    }))
}

/// Дописать в блок `page` готовый вызов следующей страницы и проверить, что смещение
/// применено: удалённый узел прежней версии параметра не знает и вернул бы первую
/// страницу ещё раз, а клиент ходил бы по кругу.
fn annotate_page(mut result: CallToolResult, unknown: &ParamDiagnostics) -> CallToolResult {
    let Some((tool, args)) = &unknown.call else {
        return result;
    };
    // Ответ без страниц и наборов не разбирается: на больших ответах это заметно.
    let moved = page::requested_offset(Some(args)) > 0
        || unknown.remote && page::asks_import_path(tool, args);
    for block in &mut result.content {
        let ContentBlock::Text(text) = block else {
            continue;
        };
        if !(moved || text.text.contains("\"page\"") || text.text.contains("\"repos\"")) {
            continue;
        }
        if let Ok(mut payload) = serde_json::from_str::<serde_json::Value>(&text.text) {
            if page::finish(&mut payload, tool, args, unknown.remote) {
                text.text = payload.to_string();
            }
        }
    }
    if let Some(payload) = result
        .structured_content
        .as_mut()
        .filter(|payload| payload.is_object())
    {
        page::finish(payload, tool, args, unknown.remote);
    }
    result
}

/// Дописать в готовый ответ неизвестные ключи и конфликт критериев поиска.
///
/// Формы ответа те же, что у `strip_meta`: вложенный JSON в `content[*].text`
/// (ответы core-tools) и `structuredContent` (structured output). Правка идёт
/// по сериализованному `CallToolResult`; при любой неожиданности возвращается
/// исходный результат — предупреждение не должно ломать ответ.
fn annotate_param_diagnostics(
    result: CallToolResult,
    unknown: &ParamDiagnostics,
) -> CallToolResult {
    if unknown.names.is_empty()
        && unknown.search_conflict.is_none()
        && unknown.unknown_language.is_none()
        && unknown.blank.is_empty()
        && unknown.not_applied.is_empty()
    {
        return result;
    }
    let mut value = match serde_json::to_value(&result) {
        Ok(v) => v,
        Err(_) => return result,
    };
    let allowed_note = unknown.allowed_note();
    let mut payload = serde_json::json!({
        "unknown_params": &unknown.names,
        "unknown_params_note": format!(
            "Ключ(и) не распознаны сервером и не применены: {}. Ответ мог быть построен без \
             запрошенного отбора. {}",
            unknown.names.join(", "),
            allowed_note
        ),
    });
    if unknown.names.is_empty() {
        payload = serde_json::json!({});
    }
    if let Some(conflict) = &unknown.search_conflict {
        payload["search_param_conflict"] = conflict.clone();
    }
    if let Some(note) = &unknown.unknown_language {
        payload["unknown_language"] = serde_json::json!(note);
    }
    if !unknown.blank.is_empty() {
        payload["empty_params_ignored"] = serde_json::json!(&unknown.blank);
    }
    if !unknown.not_applied.is_empty() {
        let reasons: BTreeMap<_, _> = unknown.not_applied.iter().cloned().collect();
        payload["params_not_applied"] = serde_json::json!(reasons);
    }
    let mut patched = false;
    if let Some(content) = value.get_mut("content").and_then(|c| c.as_array_mut()) {
        for item in content.iter_mut() {
            let text = match item.get("text").and_then(|t| t.as_str()) {
                Some(t) => t.to_string(),
                None => continue,
            };
            let Ok(mut inner) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let Some(obj) = inner.as_object_mut() else {
                continue;
            };
            if let Some(extra) = payload.as_object() {
                for (k, v) in extra {
                    obj.insert(k.clone(), v.clone());
                }
            }
            if let Ok(s) = serde_json::to_string(&inner) {
                if let Some(slot) = item.get_mut("text") {
                    *slot = serde_json::Value::String(s);
                    patched = true;
                }
            }
        }
    }
    if let Some(sc) = value
        .get_mut("structuredContent")
        .and_then(|s| s.as_object_mut())
    {
        if let Some(extra) = payload.as_object() {
            for (k, v) in extra {
                sc.insert(k.clone(), v.clone());
            }
            patched = true;
        }
    }
    if !patched {
        return result;
    }
    serde_json::from_value(value).unwrap_or(result)
}

impl CodeIndexServer {
    /// Ключ кэша для (tool, args), если репо локальный и инструмент кэшируем.
    /// `None` → не кэшировать: remote-репо (federation инвалидируется на
    /// удалённой ноде, не локальным watcher'ом), health/get_stats, нет `repo`,
    /// кэш выключен.
    fn cache_key_if_local(&self, tool: &str, args: &serde_json::Value) -> Option<String> {
        if !self.cache.enabled() || !is_cacheable_tool(tool) {
            return None;
        }
        let repo = args.get("repo").and_then(|v| v.as_str())?;
        let repos = self.repos.load();
        let entry = repos.get(repo)?;
        if !entry.is_local {
            return None;
        }
        // Свежесть проверяется ПО ФАЙЛУ уже на выдаче/записи (response_is_stale),
        // а не подавлением кэша всего репо — здесь ключ строим всегда.
        Some(ServeCache::key(repo, tool, args))
    }

    /// Положить успешный результат в кэш (no-op при `key=None`, ошибке или
    /// `is_error`). Вызывается на каждом пути возврата `call_tool`.
    /// Per-file свежесть: НЕ кэшируем ответ, построенный на не догнавшем индексе
    /// (хоть один файл-источник «грязный»). Зависимые файлы регистрируются в
    /// обратном индексе для точечной инвалидации.
    /// Перепроверить расхождение версий данных на готовом ответе core-tool (#33).
    ///
    /// Кэшированный ответ мог быть построен на устаревшей базе: после пересбора
    /// предупреждение обязано исчезнуть, поэтому прежние поля снимаются и
    /// ставятся заново по ТЕКУЩЕМУ состоянию базы этого repo. На свежем индексе
    /// полей в ответе нет.
    ///
    /// Remote-репо не трогаем: версию ставит исполняющая нода, иначе на origin
    /// появились бы данные чужого repo.
    async fn annotate_repo_response(
        &self,
        repo: &str,
        value: serde_json::Value,
    ) -> serde_json::Value {
        let Some(entry) = self.repos.load().get(repo).cloned() else {
            return value;
        };
        if !entry.is_local {
            return value;
        }
        let storage = entry.storage_pool();
        let root = entry.root_path.as_deref();
        let value = crate::mcp::tools::clear_data_version_annotation(value);
        crate::mcp::tools::annotate_stale_index(value, storage, root).await
    }

    /// Сбросить кэш repo, если базу изменил другой процесс (issue #101). Без
    /// этого serve по stdio и serve без `[[cache_targets]]` у демона до часа
    /// отдавали ответы по удалённому и не видели добавленного.
    async fn sync_cache_with_index(&self, repo: &str) {
        let Some(storage) = self.repos.load().get(repo).and_then(|e| e.storage.clone()) else {
            return;
        };
        if let Some(mark) = storage.change_mark().await {
            self.cache.sync_index_mark(repo, mark);
        }
    }

    fn maybe_cache(
        &self,
        key: &Option<String>,
        repo: &str,
        result: &Result<CallToolResult, ErrorData>,
        epoch_before: u64,
    ) {
        let (Some(k), Ok(res)) = (key, result) else {
            return;
        };
        // Индекс сдвинулся, пока считался ответ: демон прислал сигнал об
        // изменении файлов. Ответ мог быть построен на данных ДО фиксации
        // батча, а «грязные» пометки к этому моменту уже сняты — проверка по
        // ним такого не заметит. Такой ответ в кэш не берём.
        if self.cache.epoch(repo) != epoch_before {
            return;
        }
        if res.is_error.unwrap_or(false) {
            return;
        }
        let Ok(s) = serde_json::to_string(res) else {
            return;
        };
        // Служебный отказ, отданный успешным результатом (M-7): «демон
        // недоступен», «идёт индексация», «файл не найден». Зависимых файлов у
        // него нет, точечная инвалидация до него не достаёт — в кэш не берём,
        // иначе отказ переживает устранение своей причины.
        if let Some(inner) = extract_inner_value(&s) {
            if is_transient_failure(&inner) {
                return;
            }
        }
        let meta = extract_meta_obj(&s);
        if let Some(m) = &meta {
            if self.meta_has_stale(repo, m) {
                return; // ответ на не догнавшем индексе — не кэшируем
            }
        }
        let deps = meta.as_ref().map(meta_dependent_files).unwrap_or_default();
        // Окончательная сверка поколения — в `insert_if_epoch`, одной операцией
        // со вставкой: сброс между проверкой выше и вставкой не пропустит
        // старый ответ обратно в кэш.
        self.cache.pause_point("before_cache_insert");
        let tool = k.strip_prefix(repo).and_then(|tail| tail.split('|').nth(1));
        if matches!(tool, Some("get_callers" | "get_call_tree" | "find_path"))
            && self
                .repos
                .load()
                .get(repo)
                .is_some_and(|entry| entry.language.as_deref() == Some("bsl"))
        {
            // BSL graph resolution can change when a callee is edited or a new
            // module appears. Neither file has to be in the cached answer.
            self.cache
                .insert_if_epoch(k.clone(), Arc::new(s), repo, &[], None, epoch_before);
            return;
        }
        if deps.len() > MAX_TRACKED_FILES {
            // Без списка файлов ответ сносит любая правка репозитория, как у графа выше.
            let (payload, _) = strip_meta(&s);
            self.cache
                .insert_if_epoch(k.clone(), Arc::new(payload), repo, &[], None, epoch_before);
            return;
        }
        if deps.is_empty() {
            // Ответ ни к одному файлу не привязан (пустой результат поиска,
            // обход графа вызовов) — обычной инвалидацией не вытесняется,
            // поэтому кладём на короткий срок (M-7).
            self.cache.insert_if_epoch(
                k.clone(),
                Arc::new(s),
                repo,
                &deps,
                Some(DEPLESS_TTL),
                epoch_before,
            );
        } else {
            self.cache
                .insert_if_epoch(k.clone(), Arc::new(s), repo, &deps, None, epoch_before);
        }
    }

    /// Ответ построен на НЕ догнавшем индексе? Проверка ПО ФАЙЛУ: для каждого
    /// файла-источника (`_meta.file_mtimes`) сверяем index_mtime с observed-mtime
    /// диска (`dirty`). `true` → хоть один файл «грязный» (на диске новее индекса).
    fn response_is_stale(&self, repo: &str, payload: &str) -> bool {
        match extract_meta_obj(payload) {
            Some(m) => self.meta_has_stale(repo, &m),
            None => false,
        }
    }

    /// Есть ли среди файлов `_meta.file_mtimes` хоть один «грязный» относительно
    /// своего index_mtime (см. `ServeCache::is_path_stale`).
    fn meta_has_stale(&self, repo: &str, meta: &serde_json::Value) -> bool {
        let Some(mtimes) = meta.get("file_mtimes").and_then(|m| m.as_object()) else {
            return false;
        };
        for (path, idx) in mtimes {
            if let Some(index_mtime) = idx.as_i64() {
                if self.cache.is_path_stale(repo, path, index_mtime) {
                    return true;
                }
            }
        }
        false
    }

    /// Единая схема пяти поисков для list/get и проверки неизвестных параметров.
    fn effective_search_schema(&self, mut tool: Tool) -> Tool {
        if !multi_repo::supports_multi_repo(tool.name.as_ref()) {
            return tool;
        }
        let is_object = tool.name.as_ref() == "get_object_structure";
        let schema = Arc::make_mut(&mut tool.input_schema);
        if let Some(properties) = schema.get_mut("properties").and_then(|v| v.as_object_mut()) {
            properties.insert("repo".into(), serde_json::json!({
                "type": "string",
                "description": format!("Зарегистрированный алиас либо маска алиасов (*, ?). Точный алиас имеет приоритет; максимум восемь repo. Несовместим с repos. Доступные: {}. Умолчание: {}.",
                    format_repo_list(&self.repo_aliases()), self.effective_default_repo().as_deref().unwrap_or("нет"))
            }));
            properties.insert("repos".into(), serde_json::json!({
                "type": "array", "items": {"type": "string", "minLength": 1}, "minItems": 1, "maxItems": 8,
                "description": "Непустой список зарегистрированных алиасов; повторы удаляются с сохранением порядка. Несовместим с repo. Ответ набора: result.repos с repo/status/payload."
            }));
            properties
                .entry("limit")
                .or_insert_with(|| serde_json::json!({"type": "integer"}));
            properties.insert("max_response_bytes".into(), serde_json::json!({
                "type": "integer", "minimum": 1,
                "description": if is_object { "Бюджет одиночного ответа либо всего набора repo в байтах; зажимается серверным потолком." }
                    else { "Только multi-repo: общий бюджет всего ответа в байтах, зажимается серверным потолком." }
            }));
            if let Some(limit) = properties.get_mut("limit").and_then(|v| v.as_object_mut()) {
                limit.insert("description".into(), serde_json::json!(if is_object {
                    "Размер страницы списка объектов 1–50, default 50; для набора repo — общий лимит."
                } else {
                    "Multi-repo: общий лимит находок 1–500, default 100. В одиночном repo — размер страницы, умолчание и предел у инструмента свои."
                }));
            }
        }
        if let Some(required) = schema.get_mut("required").and_then(|v| v.as_array_mut()) {
            required.retain(|v| v.as_str() != Some("repo"));
        }
        // Селектор проверяется при вызове. Логические ограничения в схеме
        // мешают некоторым клиентам скомпилировать весь список инструментов.
        schema.insert("description".into(), serde_json::json!(
            "Multi-repo: укажите либо repo, либо repos. Оба поля можно опустить при наличии репозитория по умолчанию. Последовательное выполнение с общим бюджетом 4096 файлов, 64 MiB сжатых и 64 MiB распакованных данных, до 30 секунд и tool_timeout. Дополнительный grep расходует тот же бюджет."
        ));
        tool
    }

    /// Подсказка, если файлов на запрошенном языке в индексе нет (#210): иначе
    /// опечатка в `language` неотличима от «ничего не нашлось».
    pub(crate) async fn unknown_language(&self, repo: &str, language: &str) -> Option<String> {
        let entry = self.repos.load().get(repo).cloned()?;
        if !entry.is_local || language.is_empty() {
            return None;
        }
        let storage = entry.storage_pool().get().await.ok()?;
        let known = storage.languages_without(language).ok()??;
        Some(format!(
            "Файлов на языке '{language}' в индексе этого репозитория нет. Есть: {}.",
            known.join(", ")
        ))
    }

    /// Ключи вызова, которых нет в схеме инструмента. Имя объекта под чужим
    /// ключом сюда не попадает: его уже перенёс `IndexTool::adopt_object_name`.
    fn param_diagnostics(
        &self,
        name: &str,
        arguments: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> ParamDiagnostics {
        let Some(arguments) = arguments else {
            return ParamDiagnostics::default();
        };
        let Some(tool) = self.get_tool(name) else {
            return ParamDiagnostics::default();
        };
        let Some(props) = tool
            .input_schema
            .get("properties")
            .and_then(|p| p.as_object())
        else {
            return ParamDiagnostics::default();
        };
        let mut names: Vec<String> = arguments
            .keys()
            .filter(|k| !props.contains_key(*k))
            .cloned()
            .collect();
        let search_conflict = grep_search_conflict(name, arguments);
        if names.is_empty() && search_conflict.is_none() {
            return ParamDiagnostics::default();
        }
        names.sort();
        let mut allowed: Vec<String> = props.keys().cloned().collect();
        allowed.sort();
        ParamDiagnostics {
            names,
            allowed,
            search_conflict,
            ..Default::default()
        }
    }

    /// Финальная обработка результата перед отдачей клиенту: сессионный дедуп
    /// ре-доставки (опустить строки табличного результата, уже отданные в ЭТОЙ
    /// сессии). Применяется ПОСЛЕ кэша — кэш хранит ПОЛНЫЙ результат
    /// (session-independent), а дедуп специфичен для сессии и в кэш не пишется.
    /// Нетабличные результаты и ошибки проходят без изменений.
    fn finish(
        &self,
        session_id: &Option<String>,
        dedup_scope: &str,
        result: Result<CallToolResult, ErrorData>,
        unknown: &ParamDiagnostics,
    ) -> Result<CallToolResult, ErrorData> {
        self.finish_with_budget(session_id, dedup_scope, result, unknown, None)
    }

    fn finish_with_budget(
        &self,
        session_id: &Option<String>,
        dedup_scope: &str,
        result: Result<CallToolResult, ErrorData>,
        unknown: &ParamDiagnostics,
        multi_budget: Option<usize>,
    ) -> Result<CallToolResult, ErrorData> {
        let response =
            self.finish_delivery(session_id, dedup_scope, result, unknown, multi_budget)?;
        Ok(self.attach_update_notice(
            session_id.as_deref(),
            response,
            multi_budget,
            std::time::Instant::now(),
        ))
    }

    /// Напоминание о новом выпуске — отдельный последний текстовый блок.
    ///
    /// Добавляется уже после кэша, дедупа, среза `_meta` и подгонки под бюджет:
    /// `content[0]` и `structuredContent` не меняются, в кэш и в данные
    /// федерации блок не попадает. Ошибки и служебные отказы (`daemon_offline`,
    /// `indexing` и т. п.) напоминание не получают. При нехватке бюджета блок
    /// откладывается до следующего успешного ответа.
    fn attach_update_notice(
        &self,
        session_id: Option<&str>,
        mut response: CallToolResult,
        multi_budget: Option<usize>,
        now: std::time::Instant,
    ) -> CallToolResult {
        if response.is_error.unwrap_or(false) {
            return response;
        }
        let Some(notice) = self.update_notices.pending() else {
            return response;
        };
        if !self.update_notices.is_due(session_id, &notice, now) || is_service_refusal(&response) {
            return response;
        }
        let block = ContentBlock::text(notice.text());
        let bytes = multi_budget.unwrap_or_else(cap::response_cap_hard);
        let fits = match (serde_json::to_vec(&response), serde_json::to_vec(&block)) {
            // Запятая между блоками занимает один байт.
            (Ok(body), Ok(extra)) => body.len() + extra.len() < bytes,
            _ => false,
        };
        if !fits {
            return response;
        }
        if self.update_notices.claim(session_id, &notice, now) {
            response.content.push(block);
        }
        response
    }

    fn finish_delivery(
        &self,
        session_id: &Option<String>,
        dedup_scope: &str,
        result: Result<CallToolResult, ErrorData>,
        unknown: &ParamDiagnostics,
        multi_budget: Option<usize>,
    ) -> Result<CallToolResult, ErrorData> {
        let res = match result {
            Ok(res) if res.is_error.unwrap_or(false) => {
                return Ok(unknown.annotate_argument_error(res));
            }
            Ok(res) => res,
            Err(error) => return Err(error),
        };
        // Нераспознанные ключи дописываем ДО дедупа и среза `_meta`: ответ на
        // повторный вызов тоже должен их нести.
        let annotated = annotate_param_diagnostics(annotate_page(res, unknown), unknown);
        let mut delivery = None;
        let mut preparation_error = None;
        // Ответ одного репозитория наборов не несёт и здесь не разбирается.
        let sets = annotated
            .structured_content
            .as_ref()
            .is_some_and(|value| value["result"].get("repos").is_some())
            || annotated.content.iter().any(
                |block| matches!(block, ContentBlock::Text(text) if text.text.contains("\"repos\"")),
            );
        if let Some(value) = sets
            .then(|| serde_json::to_value(&annotated).ok())
            .flatten()
        {
            let value = tools::map_response_payload(value, |mut payload| {
                if let Some(groups) = payload
                    .get_mut("result")
                    .and_then(|r| r.get_mut("repos"))
                    .and_then(|v| v.as_array_mut())
                {
                    let delivery =
                        delivery.insert(self.dedup.begin_delivery(session_id.as_deref()));
                    let prepared = (|| -> Result<(), serde_json::Error> {
                        for group in groups {
                            let repo = group
                                .get("repo")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if let Some(single) = group.get_mut("payload") {
                                let response = CallToolResult::structured(single.take());
                                let serialized = serde_json::to_string(&response)?;
                                let scope = format!("{}|{}", dedup_scope, repo);
                                let (serialized, _) = delivery.process(&scope, &serialized);
                                let response: serde_json::Value =
                                    serde_json::from_str(&serialized)?;
                                *single = response
                                    .get("structuredContent")
                                    .cloned()
                                    .unwrap_or(serde_json::Value::Null);
                            }
                        }
                        Ok(())
                    })();
                    preparation_error = prepared.err();
                    multi_repo::strip_internal(&mut payload);
                }
                payload
            });
            if let Some(delivery) = delivery {
                if let Some(error) = preparation_error {
                    return Err(ErrorData::internal_error(error.to_string(), None));
                }
                let mut value = value;
                if let Some(bytes) = multi_budget {
                    let args = unknown.call.as_ref().map(|(_, args)| args.clone());
                    multi_repo::fit_multi_response(
                        &mut value,
                        dedup_scope,
                        &args.unwrap_or_default(),
                        bytes,
                    )
                    .map_err(|e| ErrorData::invalid_params(e, None))?;
                }
                let scopes: Vec<String> = value["structuredContent"]["result"]["repos"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|group| group.get("payload").is_some())
                    .map(|group| {
                        format!(
                            "{}|{}",
                            dedup_scope,
                            group.get("repo").and_then(|v| v.as_str()).unwrap_or("")
                        )
                    })
                    .collect();
                let response: CallToolResult = serde_json::from_value(value)
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
                delivery.commit(scopes.iter().map(String::as_str));
                return Ok(response);
            }
        }
        let Ok(s) = serde_json::to_string(&annotated) else {
            return Ok(annotated);
        };
        // 1. Сессионный дедуп ре-доставки (опустить уже отданные в этой сессии
        //    строки табличного результата). Выключен → проходим без изменений.
        //    Продолжение списка отдаётся целиком: из страницы строки не убираем.
        let continued = page::requested_offset(unknown.call.as_ref().map(|(_, args)| args)) > 0;
        let (s, elided) = if self.dedup.enabled() && !continued {
            let scope = delivery_scope(dedup_scope, unknown.call.as_ref());
            self.dedup.process(session_id.as_deref(), &scope, &s)
        } else {
            (s, 0)
        };
        // 2. Срез служебного `_meta` перед отдачей клиенту (раньше это делал
        //    прокси mcp-cache-ci; теперь serve самодостаточен в ci-цепочке).
        let (s, meta_stripped) = strip_meta(&s);
        // Ничего не изменилось → отдаём уже дополненный результат без пересборки.
        if elided == 0 && !meta_stripped {
            return Ok(annotated);
        }
        match serde_json::from_str::<CallToolResult>(&s) {
            Ok(new_res) => Ok(new_res),
            Err(_) => Ok(annotated),
        }
    }

    /// Ответ клиенту, когда вызов инструмента не уложился в предел времени
    /// (`[mcp].tool_timeout_sec`). В кэш такой ответ не кладём («maybe_cache» не
    /// вызывается): ошибка не должна переиспользоваться между вызовами.
    fn tool_timeout_result(
        &self,
        session_id: &Option<String>,
        dedup_scope: &str,
        limit: Duration,
    ) -> Result<CallToolResult, ErrorData> {
        let secs = limit.as_secs();
        tracing::warn!(
            scope = %dedup_scope,
            secs,
            "вызов инструмента прерван по пределу времени {} — соединение возвращено в пул",
            secs
        );
        let text = format!(
            "вызов не уложился в {} с и прерван; предел — `[mcp].tool_timeout_sec` в daemon.toml; \
             повторите запрос уже, например с `path_glob`",
            secs
        );
        self.finish(
            session_id,
            dedup_scope,
            Ok(CallToolResult::error(vec![ContentBlock::text(text)])),
            &ParamDiagnostics::default(),
        )
    }
}

impl ServerHandler for CodeIndexServer {
    fn get_info(&self) -> ServerConfig {
        // enable_tool_list_changed: даём клиенту знать, что мы способны
        // отправлять `notifications/tools/list_changed`. Сама отправка
        // подключится на этапе 1.7 (file-watch на daemon.toml вызовет
        // rebuild active set и notify_tool_list_changed через peer).
        let caps = ServerCapabilities::builder()
            .enable_tools()
            .enable_tool_list_changed()
            .build();
        ServerConfig::new(caps).with_server_info(Implementation::new(
            "code-index-mcp",
            env!("CARGO_PKG_VERSION"),
        ))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut tools = self.tool_router.list_all();
        let extension_snapshot = self.extension_tools.load();
        for ext in extension_snapshot.iter() {
            tools.push(extension_tool_to_rmcp(ext.as_ref()));
        }
        // Если задан whitelist через `daemon.toml [tools].enabled` —
        // оставляем только перечисленные tools. Модель видит ровно тот
        // набор, который оператор разрешил; без whitelist (`None`) фильтр
        // не применяется (поведение до v0.10.x).
        if let Some(allowed) = self.allowed_tools.as_ref().as_ref() {
            tools.retain(|t| allowed.contains(t.name.as_ref()));
        }
        // Массовый режим: инструмент не в `[mcp].mass_mode_tools` → убираем его
        // plural-параметр (`names`/`full_names`) из схемы, чтобы модель не
        // видела опцию пачки. Дефолт — пустой список → выключено у всех.
        for (name, plural) in MASS_MODE_PARAMS {
            if !self.mass_mode_tools.contains(*name) {
                if let Some(tool) = tools.iter_mut().find(|t| t.name.as_ref() == *name) {
                    strip_mass_mode_param(tool, plural);
                }
            }
        }
        // Параметр `repo`: в описании — перечень доступных алиасов; если
        // умолчание задано (или репозиторий единственный) — `repo` убирается
        // из `required`, потому что сервер подставляет его сам (шаг «0c»).
        let repo_aliases = self.repo_aliases();
        let default_repo = self.effective_default_repo();
        for tool in tools.iter_mut() {
            if schema_declares_repo(&tool.input_schema) {
                annotate_repo_param(tool, &repo_aliases, default_repo.as_deref());
            }
        }
        tools = tools
            .into_iter()
            .map(|tool| self.effective_search_schema(tool))
            .collect();
        // Стабильный порядок (как у tool_router::list_all): по имени.
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(ListToolsResult {
            tools,
            meta: None,
            next_cursor: None,
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // Session id из HTTP-заголовка `mcp-session-id`: rmcp вкладывает
        // `http::request::Parts` в `context.extensions` (tower.rs), а оттуда оно
        // попадает в `RequestContext.extensions`. Нужен для сессионного дедупа
        // ре-доставки — ключ «что уже отдано в этой сессии».
        let session_id: Option<String> = context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|p| p.headers.get("mcp-session-id"))
            .and_then(|v| v.to_str().ok())
            .filter(|_| {
                context
                    .protocol_version()
                    .is_none_or(|v| v.has_initialize())
            })
            .map(|s| s.to_string());
        tracing::debug!(session = session_id.is_some(), tool = %request.name.as_ref(), "call_tool");

        // Ключи, которых нет в схеме инструмента, serde отбрасывает молча:
        // ответ выглядит исправным, а отбор не сработал (issue #22). Считаем их
        // до разбора аргументов — и дописываем в каждый ответ этого вызова
        // (включая ответ из кэша и ответ extension-tool).
        let extension = self
            .extension_tools
            .load()
            .iter()
            .find(|tool| tool.name() == request.name.as_ref())
            .cloned();
        // Схема та же, что в `tools/list`: у инструментов с набором репозиториев она шире
        // собственной схемы инструмента (`limit` у `get_object_structure`).
        let schema = self
            .get_tool(request.name.as_ref())
            .map(|tool| serde_json::Value::Object(tool.input_schema.as_ref().clone()))
            .unwrap_or_default();
        let mut blanks = args::Blanks::default();
        if let Some(arguments) = request.arguments.as_mut() {
            args::normalize(arguments);
            multi_repo::drop_empty_selectors(arguments);
            blanks = args::drop_blank(request.name.as_ref(), &schema, arguments);
            if let Some(tool) = &extension {
                tool.adopt_object_name(arguments);
            }
        }
        let mut unknown = self.param_diagnostics(request.name.as_ref(), request.arguments.as_ref());
        unknown.blank = blanks.names.clone();
        if let Some(arguments) = &request.arguments {
            unknown.not_applied = args::not_applied(request.name.as_ref(), arguments);
        }

        // 0. Whitelist-проверка ДО router-диспетча. Модель может вызвать
        // tool, отсутствующий в `tools/list` (из системного промпта, из
        // памяти обучения, из CLAUDE.md проекта) — без этой проверки
        // вызов уйдёт в router и выполнится. Дублирует фильтр в
        // `list_tools` намеренно (двойная защита).
        if let Some(allowed) = self.allowed_tools.as_ref().as_ref() {
            if !allowed.contains(request.name.as_ref()) {
                return Err(ErrorData::invalid_params(
                    format!(
                        "tool '{}' is disabled by [tools].enabled whitelist in daemon.toml",
                        request.name
                    ),
                    None,
                ));
            }
        }
        // 0b. Массовый режим выключен для этого инструмента? Отбиваем вызов с
        // plural-параметром (`names`/`full_names`). Дублирует стрип схемы в
        // `list_tools` (двойная защита: модель может прислать параметр из
        // памяти/системного промпта, минуя `tools/list`). Одиночный
        // `name`/`full_name` всегда проходит.
        if let Some((_, plural)) = MASS_MODE_PARAMS
            .iter()
            .find(|(n, _)| *n == request.name.as_ref())
        {
            if !self.mass_mode_tools.contains(request.name.as_ref()) {
                let has_plural = request
                    .arguments
                    .as_ref()
                    .and_then(|m| m.get(*plural))
                    .map(|v| !v.is_null())
                    .unwrap_or(false);
                if has_plural {
                    return Err(ErrorData::invalid_params(
                        format!(
                            "массовый режим ('{}') для tool '{}' выключен — добавьте его в \
                             [mcp].mass_mode_tools (daemon.toml) либо передайте одиночный параметр",
                            plural, request.name
                        ),
                        None,
                    ));
                }
            }
        }
        // Неверное значение — ошибка, а не пустой ответ (#210).
        if let Some(arguments) = &request.arguments {
            let problems = args::check(
                request.name.as_ref(),
                extension.is_some(),
                &schema,
                arguments,
                &unknown.names,
                &blanks,
            );
            if !problems.is_empty() {
                let result = CallToolResult::structured_error(args::refusal(&problems));
                return self
                    .finish(&session_id, request.name.as_ref(), Ok(result), &unknown)
                    .map(Into::into);
            }
        }
        // Набор распознаётся после whitelist/mass-mode, до подстановки repo и кэша.
        let search_snapshot = self.repos.load_full();
        let selector_args = request.arguments.clone().unwrap_or_default();
        if !multi_repo::supports_multi_repo(request.name.as_ref())
            && selector_args.contains_key("repos")
        {
            return Err(ErrorData::invalid_params(
                "repos не поддерживается этим инструментом",
                None,
            ));
        }
        if request.name == "list_files"
            && !unknown.names.is_empty()
            && [
                "pattern",
                "glob",
                "path_glob",
                "path_prefix",
                "path",
                "language",
            ]
            .iter()
            .all(|key| {
                selector_args.get(*key).is_none_or(|value| {
                    value.is_null() || value.as_str().is_some_and(|s| s.trim().is_empty())
                })
            })
        {
            return Err(ErrorData::invalid_params(
                format!(
                    "Неизвестные параметры list_files: {}. Уточните фильтр. {}",
                    unknown.names.join(", "),
                    unknown.allowed_note()
                ),
                Some(serde_json::json!({"unknown_params": unknown.names})),
            ));
        }
        if multi_repo::supports_multi_repo(request.name.as_ref()) {
            let aliases: Vec<String> = search_snapshot.keys().cloned().collect();
            let selected = multi_repo::resolve_repo_selector(&selector_args, &aliases)
                .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
            if let Some(selected) = selected {
                if selected.is_single() {
                    request
                        .arguments
                        .get_or_insert_with(Default::default)
                        .insert("repo".to_string(), serde_json::json!(selected.repos[0]));
                } else {
                    if page::requested_offset(Some(&selector_args)) > 0 {
                        return Err(ErrorData::invalid_params(
                            "offset не применяется к набору репозиториев: у каждого своё \
                             продолжение. Возьмите next_call нужной группы (в её page или рядом \
                             с repo) или передайте один repo",
                            None,
                        ));
                    }
                    unknown.remember_call(&request.name, selector_args.clone());
                    let bytes = multi_repo::resolve_response_bytes(&selector_args)
                        .map_err(|e| ErrorData::invalid_params(e, None))?;
                    let value = self
                        .execute_multi_repo(
                            request.name.as_ref(),
                            serde_json::Value::Object(selector_args),
                            selected.repos,
                            search_snapshot.clone(),
                            bytes,
                        )
                        .await
                        .map_err(|e| ErrorData::invalid_params(e, None))?;
                    return self
                        .finish_with_budget(
                            &session_id,
                            request.name.as_ref(),
                            Ok(CallToolResult::structured(value)),
                            &unknown,
                            Some(bytes),
                        )
                        .map(Into::into);
                }
            }
        }

        // 0c. Параметр `repo` не передан? Подставляем алиас по умолчанию
        // (`[mcp].default_repo`, иначе единственный репозиторий) — до разбора
        // аргументов и расчёта ключа кэша, чтобы кэш и сессионный отсев
        // считались уже с подставленным repo. Умолчания нет — единый отказ с
        // перечнем доступных алиасов (тот же текст, что в ветке extension).
        // Инструменты без обязательного `repo` (get_stats, health) не трогаем.
        let accepts_repo = self.tool_accepts_repo(request.name.as_ref());
        if accepts_repo && !repo_param_present(&request.arguments) {
            let aliases = self.repo_aliases();
            match self.effective_default_repo() {
                Some(alias) => {
                    request
                        .arguments
                        .get_or_insert_with(Default::default)
                        .insert("repo".to_string(), serde_json::Value::String(alias));
                }
                None => {
                    return Err(ErrorData::invalid_params(
                        missing_repo_message(&aliases),
                        None,
                    ))
                }
            }
        }
        // Кэш результатов (встроенная форма прокси): ключ {repo}|{tool}|{hash}.
        // Кэшируем только LOCAL-репо и кэшируемые инструменты (federation,
        // health, get_stats минуют кэш — `cache_key_if_local` вернёт None).
        // На промахе считаем как обычно и кладём результат в кэш на каждом
        // пути возврата через `maybe_cache`.
        let args_val = request
            .arguments
            .clone()
            .map(serde_json::Value::Object)
            .unwrap_or_else(|| serde_json::Value::Object(Default::default()));
        if let Some(arguments) = request.arguments.clone() {
            unknown.remote = arguments
                .get("repo")
                .and_then(|repo| repo.as_str())
                .and_then(|repo| search_snapshot.get(repo))
                .is_some_and(|entry| !entry.is_local);
            unknown.remember_call(&request.name, arguments);
        }
        // Имя репо (если есть) — для per-file свежести кэша и обратного индекса.
        let repo_opt = args_val
            .get("repo")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if let (Some(repo), Some(language)) = (
            repo_opt.as_deref(),
            args_val.get("language").and_then(|v| v.as_str()),
        ) {
            unknown.unknown_language = self.unknown_language(repo, language).await;
        }
        // Область сессионного отсева — «инструмент|репо». Без неё строки разных
        // репо с одинаковым текстом гасят друг друга: первый же запрос к соседней
        // базе приходит пустым (наблюдалось на `ut` против `ut-test`). Считаем до
        // перемещения `request` в ToolCallContext.
        let dedup_scope = format!(
            "{}|{}",
            request.name.as_ref(),
            repo_opt.as_deref().unwrap_or("")
        );
        let cache_key = self.cache_key_if_local(request.name.as_ref(), &args_val);
        // До поиска в кэше и до снятия поколения: свой же сброс не должен
        // помешать положить в кэш ответ этого вызова (#101).
        if cache_key.is_some() {
            if let Some(repo) = repo_opt.as_deref() {
                self.sync_cache_with_index(repo).await;
            }
        }
        // Поколение индекса на момент НАЧАЛА вычисления ответа (см. `maybe_cache`).
        let epoch_before = self.cache.epoch(repo_opt.as_deref().unwrap_or(""));
        if let Some(ref key) = cache_key {
            if let Some(payload) = self.cache.get(key) {
                // Per-file свежесть: не отдавать кэш, построенный на не догнавшем
                // индексе (файл-источник «грязный»); иначе — отдать из кэша.
                let repo = repo_opt.as_deref().unwrap_or("");
                if !self.response_is_stale(repo, &payload) {
                    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&payload) {
                        // #33: версия перепроверяется и на кэшированной выдаче —
                        // предупреждение не должно переживать устранение
                        // устаревания базы.
                        value = if request.name.as_ref() == "list_files" {
                            tools::clear_data_version_annotation(value)
                        } else {
                            self.annotate_repo_response(repo, value).await
                        };
                        if let Ok(res) = serde_json::from_value::<CallToolResult>(value) {
                            return self
                                .finish(&session_id, &dedup_scope, Ok(res), &unknown)
                                .map(Into::into);
                        }
                    }
                }
            }
        }

        if multi_repo::supports_multi_repo(request.name.as_ref()) {
            let repo = repo_opt.as_deref().unwrap_or("");
            let entry = search_snapshot.get(repo).cloned().ok_or_else(|| {
                ErrorData::invalid_params(unknown_repo_message(repo, &self.repo_aliases()), None)
            })?;
            let call = crate::storage::pool::CHECKOUT_LABEL.scope(
                dedup_scope.clone(),
                crate::storage::search_support::single_search_scope(self.tool_timeout, async {
                    let value = self
                        .execute_single_search(request.name.as_ref(), args_val, &entry, false)
                        .await;
                    if entry.is_local && request.name.as_ref() != "list_files" {
                        tools::annotate_stale_index(
                            value,
                            entry.storage_pool(),
                            entry.root_path.as_deref(),
                        )
                        .await
                    } else {
                        value
                    }
                }),
            );
            let value = match with_tool_timeout(self.tool_timeout, call).await {
                Ok(value) => value,
                Err(limit) => {
                    return self
                        .tool_timeout_result(&session_id, &dedup_scope, limit)
                        .map(Into::into)
                }
            };
            let result = Ok(CallToolResult::structured(value));
            self.maybe_cache(&cache_key, repo, &result, epoch_before);
            return self
                .finish(&session_id, &dedup_scope, result, &unknown)
                .map(Into::into);
        }

        // 1. Сначала core-tools — они есть всегда.
        if self.tool_router.has_route(request.name.as_ref()) {
            // Диагностические health/get_stats несут собственный блок версии
            // данных — общую пометку к ним не добавляем.
            let skip_data_version =
                matches!(request.name.as_ref(), "health" | "get_stats" | "list_files");
            let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
            // Метка выдачи — «инструмент|репо»: пул ведёт по ней учёт и называет
            // виновника затянувшегося соединения в журнале.
            let call = crate::storage::pool::CHECKOUT_LABEL.scope(dedup_scope.clone(), async {
                self.tool_router.call(tcc).await
            });
            // Вызов под общим пределом времени: не уложился — прерываем и
            // отвечаем ошибкой, соединение возвращается в пул.
            let r = match with_tool_timeout(self.tool_timeout, call).await {
                Ok(Ok(CallToolResponse::Complete(result))) => Ok(result),
                Ok(Ok(intermediate)) => return Ok(intermediate),
                Ok(Err(error)) => Err(error),
                Err(limit) => {
                    return self
                        .tool_timeout_result(&session_id, &dedup_scope, limit)
                        .map(Into::into)
                }
            };
            // #33: пометка расхождения версий ставится на КАЖДЫЙ core-ответ,
            // читающий извлечённые факты, — до выдачи и до кэширования.
            let r = if skip_data_version {
                r
            } else {
                match (r, repo_opt.as_deref()) {
                    (Ok(res), Some(repo)) => match serde_json::to_value(&res) {
                        Ok(v) => {
                            let v = self.annotate_repo_response(repo, v).await;
                            match serde_json::from_value::<CallToolResult>(v) {
                                Ok(annotated) => Ok(annotated),
                                Err(_) => Ok(res),
                            }
                        }
                        Err(_) => Ok(res),
                    },
                    (other, _) => other,
                }
            };
            self.maybe_cache(
                &cache_key,
                repo_opt.as_deref().unwrap_or(""),
                &r,
                epoch_before,
            );
            return self
                .finish(&session_id, &dedup_scope, r, &unknown)
                .map(Into::into);
        }
        // 2. Иначе — extension-tools. Ищем по имени.
        let tool_name = request.name.as_ref();
        let extension_snapshot = self.extension_tools.load();
        let ext = extension_snapshot
            .iter()
            .find(|t| t.name() == tool_name)
            .ok_or_else(|| ErrorData::invalid_params("tool not found", None))?
            .clone();
        drop(extension_snapshot);

        // Извлечь параметры. У extension-tool `args` — это `serde_json::Value`,
        // который мы передаём в `IndexTool::execute` как есть. Если клиент
        // не передал arguments — подставляем пустой объект.
        let args = request
            .arguments
            .map(serde_json::Value::Object)
            .unwrap_or_else(|| serde_json::Value::Object(Default::default()));

        // Параметр `repo` обязателен у всех tools, принимающих его. Сюда
        // попадаем уже после шага «0c» call_tool: умолчание подставлено, и
        // ошибка ниже достижима только когда `repo` не передан вовсе —
        // текст отказа общий (`missing_repo_message`), как у основных tools.
        let repo = args
            .get("repo")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ErrorData::invalid_params(missing_repo_message(&self.repo_aliases()), None)
            })?
            .to_string();

        let entry = self.repos.load().get(&repo).cloned().ok_or_else(|| {
            ErrorData::invalid_params(
                format!(
                    "unknown repo '{}'. Available: {:?}",
                    repo,
                    self.repo_aliases()
                ),
                None,
            )
        })?;

        // v0.8.1: federation для extension-tools.
        //
        // Если репо remote — форвардим вызов на удалённую ноду через
        // универсальный route /federate/extension. Удалённый сервер
        // получит {tool_name, args} и сам найдёт tool в своём
        // extension_tools snapshot, выполнит и вернёт результат.
        //
        // Раньше (до 0.8.1) здесь стоял жёсткий Err «supports only local
        // repos» — это делало BSL-tools (`get_object_structure` и т.д.)
        // нерабочими для federation-репо (боевые базы на удалённой ноде).
        if !entry.is_local {
            let payload = serde_json::json!({
                "tool_name": tool_name,
                "args": args,
            });
            let body = crate::federation::dispatcher::dispatch_remote_value(
                &self.clients,
                &entry.ip,
                entry.port,
                "extension",
                payload,
            )
            .await;
            let value: serde_json::Value =
                serde_json::from_str(&body).unwrap_or_else(|_| serde_json::json!({"raw": body}));
            return self
                .finish(
                    &session_id,
                    &dedup_scope,
                    Ok(CallToolResult::structured(value)),
                    &unknown,
                )
                .map(Into::into);
        }
        // Раньше локальные extension-tools не проверяли готовность; удалённую ветку проверяет нода.
        // Демон помечает файлы грязными до пачки; после COMMIT идёт надстройка, затем
        // finish_batch синхронно делает invalidate и только потом выставляет Ready.
        // Поэтому полный ответ видит сброс кэша, а epoch_before, снятый до ожидания,
        // не даст maybe_cache записать ответ при смене поколения. Отказ indexing
        // в кэш не входит.
        // Текстовый ответ из свежего ядра при досчёте надстройки можно кэшировать:
        // invalidate затем вытеснит его, а старый ответ отсечёт response_is_stale.
        if let Some(json) = tools::check_path_status(&entry).await {
            let value: serde_json::Value =
                serde_json::from_str(&json).unwrap_or_else(|_| serde_json::json!({"raw": json}));
            let value = tools::annotate_stale_index(
                value,
                entry.storage_pool(),
                entry.root_path.as_deref(),
            )
            .await;
            return self
                .finish(
                    &session_id,
                    &dedup_scope,
                    Ok(CallToolResult::structured(value)),
                    &unknown,
                )
                .map(Into::into);
        }
        let storage = entry.storage_pool();
        // Репозиторий другого языка — отказ сразу, ждать ему нечего.
        //
        // Тяжёлый слой надстройки ещё строится: extension-tools не должны
        // отдавать неполные данные. При прогрессивной готовности папка уже
        // Ready, поэтому одной проверки статуса демона мало — спрашиваем флаг
        // в самой базе репо. Отсутствие флага = слой завершён: база прежней
        // версии или репозиторий без надстройки.
        let refusal = match tools::language_mismatch_response(
            tool_name,
            ext.applicable_languages(),
            &repo,
            &entry,
        ) {
            Some(value) => Some(value),
            None => tools::extras_building_response(storage).await,
        };
        if let Some(value) = refusal {
            let value =
                tools::annotate_stale_index(value, storage, entry.root_path.as_deref()).await;
            return self
                .finish(
                    &session_id,
                    &dedup_scope,
                    Ok(CallToolResult::structured(value)),
                    &unknown,
                )
                .map(Into::into);
        }
        let root_path: Option<&Path> = entry.root_path.as_deref();
        let language: Option<&str> = entry.language.as_deref();

        let ctx = crate::extension::ToolContext {
            repo: &repo,
            root_path,
            language,
            storage,
        };

        // Прогон через `IndexTool::execute` и обёртка результата.
        // Единственная общая точка всех extension-tools: ответ помечается
        // расхождением версии данных (ни один инструмент по отдельности не
        // правится). Пометка ставится и на успешный, и на ошибочный ответ:
        // «ничего не найдено» на устаревшей базе неотличимо от честного нуля.
        // На свежем индексе полей нет.
        // Один scope на оба обращения к пулу: и `execute`, и `annotate_stale_index`
        // ходят в хранилище, поэтому метка выдачи должна охватывать их оба.
        let value = match with_tool_timeout(
            self.tool_timeout,
            crate::storage::pool::CHECKOUT_LABEL.scope(dedup_scope.clone(), async {
                let value = ext.execute(args, ctx).await;
                crate::mcp::tools::annotate_stale_index(value, storage, root_path).await
            }),
        )
        .await
        {
            Ok(value) => value,
            // Не уложился в предел — отвечаем ошибкой, соединение возвращается в пул.
            Err(limit) => {
                return self
                    .tool_timeout_result(&session_id, &dedup_scope, limit)
                    .map(Into::into)
            }
        };
        let r = Ok(CallToolResult::structured(value));
        self.maybe_cache(
            &cache_key,
            repo_opt.as_deref().unwrap_or(""),
            &r,
            epoch_before,
        );
        self.finish(&session_id, &dedup_scope, r, &unknown)
            .map(Into::into)
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        if !multi_repo::supports_multi_repo(name) {
            return self.tool_router.get(name).cloned().or_else(|| {
                self.extension_tools
                    .load()
                    .iter()
                    .find(|t| t.name() == name)
                    .map(|t| extension_tool_to_rmcp(t.as_ref()))
            });
        }
        if self
            .allowed_tools
            .as_ref()
            .as_ref()
            .is_some_and(|allowed| !allowed.contains(name))
        {
            return None;
        }
        let mut tool = self.tool_router.get(name).cloned().or_else(|| {
            self.extension_tools
                .load()
                .iter()
                .find(|t| t.name() == name)
                .map(|t| extension_tool_to_rmcp(t.as_ref()))
        })?;
        for (tool_name, plural) in MASS_MODE_PARAMS {
            if name == *tool_name && !self.mass_mode_tools.contains(name) {
                strip_mass_mode_param(&mut tool, plural);
            }
        }
        if schema_declares_repo(&tool.input_schema) {
            annotate_repo_param(
                &mut tool,
                &self.repo_aliases(),
                self.effective_default_repo().as_deref(),
            );
        }
        Some(self.effective_search_schema(tool))
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        // Сохраняем peer этой сессии в self.peer, чтобы потом из
        // `notify_tools_changed_if_peer()` можно было послать уведомление
        // (например, после реактивного rebuild на file-watch). Если peer
        // от предыдущей сессии уже сохранён — заменяем; rmcp гарантирует,
        // что `on_initialized` приходит на каждую сессию.
        {
            let mut guard = self.peer.lock().await;
            *guard = Some(context.peer.clone());
        }
        tracing::info!("client initialized");
    }

    /// Нестандартный метод, которого у сервера нет. rmcp по умолчанию отвечает
    /// `-32601`, где текстом служит само имя метода: клиент видит «method not
    /// found» и не понимает, жив ли сервер и что делать дальше. Отвечаем тем же
    /// кодом, но с объяснением и перечнем поддерживаемых методов. Соединение
    /// при этом остаётся живым — клиенты со своими запросами (например
    /// `server/discover` у Antigravity) доходят до `tools/list`.
    async fn on_custom_request(
        &self,
        request: CustomRequest,
        _context: RequestContext<RoleServer>,
    ) -> Result<CustomResult, ErrorData> {
        tracing::warn!(method = %request.method, "unsupported method");
        Err(ErrorData::new(
            ErrorCode::METHOD_NOT_FOUND,
            format!(
                "Method '{}' is not supported. code-index serves the standard MCP methods: \
                 initialize, notifications/initialized, tools/list, tools/call. \
                 The connection stays open — send notifications/initialized, then tools/list.",
                request.method
            ),
            Some(serde_json::json!({
                "supported": [
                    "initialize",
                    "notifications/initialized",
                    "tools/list",
                    "tools/call",
                ],
            })),
        ))
    }
}

/// Убрать из инструмента plural-параметр массового режима (`names`/`full_names`)
/// и обрезать фразу про массовый режим из описания — когда инструмента нет в
/// белом списке `[mcp].mass_mode_tools`. После этого модель не видит опцию
/// пачки в `tools/list`. Plural-параметры массовых инструментов опциональны,
/// поэтому из `required` они не удаляются (их там и нет), но на всякий случай
/// фильтруем и `required`.
/// Начало фразы про массовый режим в описании инструмента. Обрезка хвоста
/// описания привязана к этой строке, поэтому она вынесена в одно место: тест
/// `mass_mode_marker_present_in_descriptions` следит, чтобы описания массовых
/// инструментов и эта константа не разошлись при переформулировке.
const MASS_MODE_MARKER: &str = "МАССОВЫЙ РЕЖИМ";

fn strip_mass_mode_param(tool: &mut Tool, plural: &str) {
    let mut schema = tool.input_schema.as_ref().clone();
    if let Some(serde_json::Value::Object(props)) = schema.get_mut("properties") {
        props.remove(plural);
        // Описания соседних параметров тоже отсылают к списку.
        for prop in props.values_mut() {
            if let Some(serde_json::Value::String(text)) = prop.get_mut("description") {
                if text.contains(plural) {
                    let kept: String = text
                        .split_inclusive(". ")
                        .filter(|sentence| !sentence.contains(plural))
                        .collect();
                    *text = kept.trim_end().to_string();
                }
            }
        }
    }
    // Описание схемы целиком - комментарий к структуре, а не к параметру.
    let about = schema.get("description").and_then(|v| v.as_str());
    if about.is_some_and(|text| text.contains(plural)) {
        schema.remove("description");
    }
    if let Some(serde_json::Value::Array(req)) = schema.get_mut("required") {
        req.retain(|v| v.as_str() != Some(plural));
    }
    tool.input_schema = Arc::new(schema);
    // Фраза про массовый режим всегда в конце описаний массовых инструментов —
    // обрезаем хвост, чтобы описание не обещало недоступную опцию.
    if let Some(desc) = tool.description.as_ref() {
        if let Some(idx) = desc.find(MASS_MODE_MARKER) {
            let trimmed = desc[..idx].trim_end().to_string();
            tool.description = Some(std::borrow::Cow::Owned(trimmed));
        }
    }
}

/// Единый текст отказа «параметр `repo` не передан». Используется обеими
/// ветками `call_tool` (основные инструменты и extension-tools) — модель
/// должна видеть один и тот же отказ с перечнем доступных алиасов.
fn missing_repo_message(aliases: &[String]) -> String {
    format!(
        "не передан параметр 'repo'. Доступные: {}. Укажите один из них либо задайте \
         [mcp].default_repo в daemon.toml",
        format_repo_list(aliases)
    )
}

/// Перечень алиасов через запятую. Слишком длинный список не раздувает ни
/// отказ, ни описания схем: после первых 20 идёт хвост с числом остальных.
fn format_repo_list(aliases: &[String]) -> String {
    const MAX_LISTED: usize = 20;
    if aliases.len() > MAX_LISTED {
        format!(
            "{} … и ещё {} (полный список — get_stats)",
            aliases[..MAX_LISTED].join(", "),
            aliases.len() - MAX_LISTED
        )
    } else {
        aliases.join(", ")
    }
}

/// Объявляет ли схема инструмента ОБЯЗАТЕЛЬНЫЙ параметр `repo`: ключ есть в
/// `properties` и он же перечислен в `required`. Инструменты с опциональным
/// `repo` (`get_stats`) и без параметров (`health`) под правило не попадают —
/// и подстановка умолчания, и переписывание описания им не нужны.
fn schema_declares_repo(schema: &serde_json::Map<String, serde_json::Value>) -> bool {
    let has_prop = schema
        .get("properties")
        .and_then(|p| p.as_object())
        .map(|props| props.contains_key("repo"))
        .unwrap_or(false);
    let is_required = schema
        .get("required")
        .and_then(|r| r.as_array())
        .map(|req| req.iter().any(|v| v.as_str() == Some("repo")))
        .unwrap_or(false);
    has_prop && is_required
}

/// Передан ли в аргументах пригодный `repo`. Отсутствие ключа, значение
/// `null` и пустая строка равнозначны «не передан».
fn repo_param_present(args: &Option<serde_json::Map<String, serde_json::Value>>) -> bool {
    args.as_ref()
        .and_then(|m| m.get("repo"))
        .map(|v| !(v.is_null() || v.as_str().map(|s| s.is_empty()).unwrap_or(false)))
        .unwrap_or(false)
}

/// Переписать в схеме инструмента описание параметра `repo`: перечень
/// доступных алиасов, а при заданном умолчании — ещё и снятие `repo` из
/// `required` (сервер подставляет значение сам). По образцу
/// [`strip_mass_mode_param`]: клон схемы, правка, `Arc::new`.
fn annotate_repo_param(tool: &mut Tool, aliases: &[String], default: Option<&str>) {
    let mut schema = tool.input_schema.as_ref().clone();
    let Some(serde_json::Value::Object(props)) = schema.get_mut("properties") else {
        return;
    };
    let Some(repo) = props.get_mut("repo") else {
        return;
    };
    let desc = match default {
        Some(alias) => format!(
            "Алиас репозитория. Не передан — берётся '{}'. Доступные: {}.",
            alias,
            format_repo_list(aliases)
        ),
        None => format!(
            "ОБЯЗАТЕЛЕН. Алиас репозитория. Доступные: {}.",
            format_repo_list(aliases)
        ),
    };
    match repo {
        serde_json::Value::Object(obj) => {
            obj.insert("description".to_string(), serde_json::Value::String(desc));
        }
        other => {
            *other = serde_json::json!({ "type": "string", "description": desc });
        }
    }
    if default.is_some() {
        if let Some(serde_json::Value::Array(req)) = schema.get_mut("required") {
            req.retain(|v| v.as_str() != Some("repo"));
        }
    }
    tool.input_schema = Arc::new(schema);
}

/// Конвертация `IndexTool` (наш trait) в `rmcp::model::Tool` (формат для
/// `tools/list`). `input_schema` ожидаем как JSON-объект; если пришло не
/// объект — оборачиваем в пустой объект, чтобы не сломать клиент.
///
/// `Tool` помечен `#[non_exhaustive]`, поэтому используем `Tool::default()`
/// + мутацию полей вместо struct-expression.
fn extension_tool_to_rmcp(t: &dyn IndexTool) -> Tool {
    use std::borrow::Cow;
    let schema = t.input_schema();
    let schema_obj = match schema {
        serde_json::Value::Object(map) => map,
        _ => Default::default(),
    };
    let mut tool = Tool::default();
    tool.name = Cow::Owned(t.name().to_string());
    tool.description = Some(Cow::Owned(t.description().to_string()));
    tool.input_schema = Arc::new(schema_obj);
    mark_read_only(&mut tool);
    tool
}

/// Пометить инструмент `readOnlyHint`. `serve` открывает индекс только на
/// чтение, и ни один инструмент окружение не меняет. Без подсказки клиент
/// вправе выполнять вызовы одного ответа модели по очереди (Claude Code так и
/// делает), с ней — параллельно. Явно заданную подсказку не трогаем.
fn mark_read_only(tool: &mut Tool) {
    let annotations = tool
        .annotations
        .get_or_insert_with(ToolAnnotations::default);
    if annotations.read_only_hint.is_none() {
        annotations.read_only_hint = Some(true);
    }
}

/// Обернуть будущее вызова инструмента общим пределом времени. `None` — ждём
/// без ограничения (предел выключен конфигом), `Some(limit)` — по истечении
/// предела возвращаем `Err(limit)`, не дожидаясь обработчика: клиент получает
/// ошибку, а соединение из пула возвращается и очищается в `Drop for
/// PooledStorage`.
pub(crate) async fn with_tool_timeout<F: std::future::Future>(
    limit: Option<Duration>,
    fut: F,
) -> Result<F::Output, Duration> {
    match limit {
        None => Ok(fut.await),
        Some(limit) => tokio::time::timeout(limit, fut).await.map_err(|_| limit),
    }
}

// ── Тесты напоминания о выпуске в ответах инструментов ─────────────────────

#[cfg(test)]
mod update_notice_delivery_tests {
    use super::*;
    use crate::daemon_core::ipc::UpdateStatus;
    use std::time::Instant;

    fn plain_server() -> CodeIndexServer {
        CodeIndexServer::with_repos(BTreeMap::new())
    }

    fn server_with_release() -> CodeIndexServer {
        let server = plain_server();
        server.update_notices.observe_for(
            Some(&UpdateStatus::Available {
                checked_at: "now".into(),
                latest_version: "999.0.0".into(),
                release_url: format!("{}/v999.0.0", crate::daemon_core::updates::RELEASES),
                index_data_version: None,
                raises_index_data_version: None,
            }),
            env!("CARGO_PKG_VERSION"),
            Storage::INDEX_DATA_VERSION,
        );
        server
    }

    fn reply() -> CallToolResult {
        CallToolResult::structured(serde_json::json!({"result": {"count": 3}, "hint": "h"}))
    }

    fn texts(result: &CallToolResult) -> Vec<String> {
        result
            .content
            .iter()
            .map(|block| block.as_text().expect("text block").text.clone())
            .collect()
    }

    #[test]
    fn notice_is_a_separate_last_block_and_payload_is_unchanged() {
        let unknown = ParamDiagnostics::default();
        let plain = plain_server()
            .finish(&None, "get_stats|", Ok(reply()), &unknown)
            .unwrap();
        let server = server_with_release();
        let session = Some("s1".to_string());
        let first = server
            .finish(&session, "get_stats|", Ok(reply()), &unknown)
            .unwrap();
        assert_eq!(first.structured_content, plain.structured_content);
        assert_eq!(first.is_error, plain.is_error);
        let (first_texts, plain_texts) = (texts(&first), texts(&plain));
        assert_eq!(first_texts.len(), plain_texts.len() + 1);
        assert_eq!(&first_texts[..plain_texts.len()], &plain_texts[..]);
        let notice = first_texts.last().unwrap();
        assert!(notice.contains("999.0.0"), "{notice}");
        assert!(serde_json::from_str::<serde_json::Value>(notice).is_err());

        // Внутри шести часов та же сессия получает обычный ответ без заглушки.
        let second = server
            .finish(&session, "get_stats|", Ok(reply()), &unknown)
            .unwrap();
        assert_eq!(
            serde_json::to_value(&second).unwrap(),
            serde_json::to_value(&plain).unwrap()
        );
        // Другая сессия получает своё напоминание.
        let other = server
            .finish(&Some("s2".into()), "get_stats|", Ok(reply()), &unknown)
            .unwrap();
        assert_eq!(other.content.len(), plain.content.len() + 1);
        // Без известного обновления ответ не меняется.
        let none = plain_server()
            .finish(&Some("s3".into()), "get_stats|", Ok(reply()), &unknown)
            .unwrap();
        assert_eq!(
            serde_json::to_value(&none).unwrap(),
            serde_json::to_value(&plain).unwrap()
        );
    }

    #[test]
    fn reminder_returns_after_six_hours_with_injected_clock() {
        let server = server_with_release();
        let start = Instant::now();
        let count = |now: Instant| {
            server
                .attach_update_notice(Some("t"), reply(), None, now)
                .content
                .len()
        };
        assert_eq!(count(start), 2);
        assert_eq!(count(start + Duration::from_secs(60 * 60)), 1);
        assert_eq!(
            count(start + update_notice::REMIND_EVERY - Duration::from_secs(1)),
            1
        );
        assert_eq!(count(start + update_notice::REMIND_EVERY), 2);
        assert_eq!(count(start + update_notice::REMIND_EVERY), 1);
    }

    #[test]
    fn errors_and_service_refusals_neither_receive_nor_consume_the_notice() {
        let server = server_with_release();
        let session = Some("s".to_string());
        let unknown = ParamDiagnostics::default();
        let error = server
            .finish(
                &session,
                "get_stats|",
                Ok(CallToolResult::error(vec![ContentBlock::text("boom")])),
                &unknown,
            )
            .unwrap();
        assert_eq!(error.content.len(), 1);
        let refusal = server
            .finish(
                &session,
                "get_stats|",
                Ok(CallToolResult::structured(
                    serde_json::json!({"status": "daemon_offline", "message": "offline"}),
                )),
                &unknown,
            )
            .unwrap();
        assert_eq!(refusal.content.len(), 1);
        let text_refusal = server
            .finish(
                &session,
                "get_stats|",
                Ok(CallToolResult::success(vec![ContentBlock::text(
                    "{\"error\":\"not found\"}",
                )])),
                &unknown,
            )
            .unwrap();
        assert_eq!(text_refusal.content.len(), 1);
        assert!(server
            .finish(
                &session,
                "get_stats|",
                Err(ErrorData::internal_error("x", None)),
                &unknown
            )
            .is_err());
        let ok = server
            .finish(&session, "get_stats|", Ok(reply()), &unknown)
            .unwrap();
        assert_eq!(ok.content.len(), 2);
    }

    #[test]
    fn cached_payload_and_later_cache_hits_are_not_polluted() {
        let server = server_with_release();
        let unknown = ParamDiagnostics::default();
        let original = CallToolResult::structured(serde_json::json!({
            "result": {"count": 2}, "_meta": {}
        }));
        let key = Some("alpha|list_files|notice".to_string());
        server.maybe_cache(
            &key,
            "alpha",
            &Ok(original.clone()),
            server.cache.epoch("alpha"),
        );
        let cache_key = key.as_deref().unwrap();
        let cached = server.cache.get(cache_key).unwrap();
        let from_cache: CallToolResult = serde_json::from_str(&cached).unwrap();
        let delivered = server
            .finish(
                &Some("a".into()),
                "list_files|alpha",
                Ok(from_cache),
                &unknown,
            )
            .unwrap();
        assert_eq!(delivered.content.len(), 2);
        assert_eq!(server.cache.get(cache_key).unwrap(), cached);
        let hit: CallToolResult =
            serde_json::from_str(&server.cache.get(cache_key).unwrap()).unwrap();
        assert_eq!(hit.content.len(), 1);
    }

    #[test]
    fn multi_repo_budget_defers_the_notice_instead_of_exceeding_it() {
        let unknown = ParamDiagnostics::default();
        let payload = serde_json::json!({"result": {
            "repos": [{"repo": "alpha", "status": "ok", "payload": {"result": {"count": 1}}}],
            "shown": 0, "complete": true, "truncated": false
        }});
        let multi = |server: &CodeIndexServer, session: &str, bytes: usize| {
            server
                .finish_with_budget(
                    &Some(session.to_string()),
                    "list_files",
                    Ok(CallToolResult::structured(payload.clone())),
                    &unknown,
                    Some(bytes),
                )
                .unwrap()
        };
        let plain = multi(&plain_server(), "m", 100_000);
        let tight = serde_json::to_vec(&plain).unwrap().len();
        let server = server_with_release();
        let deferred = multi(&server, "m", tight);
        assert_eq!(
            serde_json::to_value(&deferred).unwrap(),
            serde_json::to_value(&plain).unwrap()
        );
        let roomy = multi(&server, "m", 100_000);
        assert_eq!(roomy.content.len(), plain.content.len() + 1);
        assert_eq!(roomy.structured_content, plain.structured_content);
        assert!(serde_json::to_vec(&roomy).unwrap().len() <= 100_000);
    }
}

// ── Тесты заменяемой таблицы репозиториев ──────────────────────────────────

#[cfg(test)]
mod repo_snapshot_tests {
    use super::*;

    fn remote_entry(ip: &str) -> RepoEntry {
        RepoEntry {
            root_path: None,
            storage: None,
            ip: ip.to_string(),
            port: crate::federation::client::DEFAULT_REMOTE_PORT,
            is_local: false,
            language: None,
            processor: None,
            git_config: RepoGitConfig::default(),
        }
    }

    #[test]
    fn replacement_is_visible_to_existing_server_clone() {
        let server = CodeIndexServer::with_repos(BTreeMap::from([(
            "old".to_string(),
            remote_entry("192.0.2.10"),
        )]));
        let existing_session = server.clone();

        server.repos.store(Arc::new(BTreeMap::from([(
            "new".to_string(),
            remote_entry("192.0.2.20"),
        )])));

        assert_eq!(existing_session.repo_aliases(), vec!["new".to_string()]);
        let entry = existing_session
            .resolve_repo("new")
            .expect("новый alias должен быть виден существующему клону");
        assert_eq!(entry.ip, "192.0.2.20");
        assert!(existing_session.resolve_repo("old").is_err());
    }

    #[tokio::test]
    async fn resolved_entry_survives_removal_from_table() {
        let root = PathBuf::from("C:/repo-before-swap");
        let storage = Storage::open_in_memory().expect("тестовая БД");
        let server = CodeIndexServer::with_storage("kept", root.clone(), storage);
        let entry = server
            .resolve_repo("kept")
            .expect("запись должна разрешиться до подмены");

        server.repos.store(Arc::new(BTreeMap::new()));

        assert_eq!(entry.local_root(), root.as_path());
        assert!(entry.storage.is_some());
        entry
            .storage_pool()
            .get()
            .await
            .expect("пул из принадлежащей копии должен оставаться жив");
    }
}

// ── Тесты массового режима ([mcp].mass_mode_tools, v0.28.0) ────────────────

#[cfg(test)]
mod mass_mode_tests {
    use super::*;
    use std::borrow::Cow;

    fn tool_with_plural(name: &str, plural: &str, desc: &str) -> Tool {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "repo": {"type": "string"},
                "name": {"type": "string"},
                plural: {"type": "array", "items": {"type": "string"}}
            },
            "required": ["repo"]
        });
        let map = match schema {
            serde_json::Value::Object(m) => m,
            _ => unreachable!(),
        };
        let mut t = Tool::default();
        t.name = Cow::Owned(name.to_string());
        t.description = Some(Cow::Owned(desc.to_string()));
        t.input_schema = Arc::new(map);
        t
    }

    #[test]
    fn strip_removes_plural_keeps_single_and_trims_desc() {
        let mut t = tool_with_plural(
            "get_function",
            "names",
            "Тело функции по точному имени. МАССОВЫЙ РЕЖИМ: передайте список в 'names'.",
        );
        strip_mass_mode_param(&mut t, "names");
        let props = t
            .input_schema
            .get("properties")
            .and_then(|v| v.as_object())
            .unwrap();
        assert!(!props.contains_key("names"), "plural удалён");
        assert!(props.contains_key("name"), "одиночный параметр цел");
        let desc = t.description.as_ref().unwrap();
        assert!(!desc.contains("МАССОВ"), "фраза обрезана: {desc}");
        assert!(
            desc.contains("Тело функции"),
            "полезная часть описания цела"
        );
    }

    #[test]
    fn strip_full_names_for_object_structure() {
        let mut t = tool_with_plural(
            "get_object_structure",
            "full_names",
            "Структура объекта. МАССОВЫЙ РЕЖИМ: передайте 'full_names'.",
        );
        strip_mass_mode_param(&mut t, "full_names");
        let props = t
            .input_schema
            .get("properties")
            .and_then(|v| v.as_object())
            .unwrap();
        assert!(!props.contains_key("full_names"));
    }

    /// Без массового режима ни одно описание не называет убранный параметр, а
    /// остальные слова описания целы.
    #[test]
    fn strip_leaves_no_mention_of_plural() {
        let router = CodeIndexServer::tool_router();
        let mut tools: Vec<(Tool, &str, &str)> = ["get_function", "get_class"]
            .into_iter()
            .map(|name| {
                (
                    router.get(name).unwrap().clone(),
                    "names",
                    "Имя ОДНОГО символа.",
                )
            })
            .collect();
        let mut structure = tool_with_plural("get_object_structure", "full_names", "Структура.");
        let mut schema = structure.input_schema.as_ref().clone();
        schema["properties"]["name"]["description"] = serde_json::json!(
            "Полное имя, например 'Catalog.Товары'. Для нескольких объектов используйте 'full_names'."
        );
        structure.input_schema = Arc::new(schema);
        tools.push((
            structure,
            "full_names",
            "Полное имя, например 'Catalog.Товары'.",
        ));
        for (mut tool, plural, single) in tools {
            strip_mass_mode_param(&mut tool, plural);
            let schema = serde_json::Value::Object(tool.input_schema.as_ref().clone());
            assert!(!schema.to_string().contains(plural), "{schema}");
            assert_eq!(schema["properties"]["name"]["description"], single);
        }
    }

    #[test]
    fn apply_empty_disables_all() {
        let server = CodeIndexServer::with_repos(Default::default()).apply_mass_mode_tools(&[]);
        assert!(
            server.mass_mode_tools.is_empty(),
            "пустой список → массовый режим выключен у всех"
        );
    }

    #[test]
    fn apply_allowlist_sets_membership() {
        let server = CodeIndexServer::with_repos(Default::default())
            .apply_mass_mode_tools(&["get_object_structure".to_string()]);
        assert!(server.mass_mode_tools.contains("get_object_structure"));
        assert!(!server.mass_mode_tools.contains("get_function"));
    }

    #[test]
    fn default_server_has_mass_mode_off() {
        // Конструктор по умолчанию — массовый режим выключен (дефолт v0.28.0).
        let server = CodeIndexServer::with_repos(Default::default());
        assert!(server.mass_mode_tools.is_empty());
    }

    #[test]
    fn mass_mode_params_cover_three_tools() {
        let names: BTreeSet<&str> = MASS_MODE_PARAMS.iter().map(|(n, _)| *n).collect();
        assert!(names.contains("get_function"));
        assert!(names.contains("get_class"));
        assert!(names.contains("get_object_structure"));
        assert_eq!(MASS_MODE_PARAMS.len(), 3);
    }

    /// M-15: обрезка хвоста описания ищет [`MASS_MODE_MARKER`]. Стоит
    /// переписать описание другими словами — параметр из схемы уберётся, а
    /// обещание пачки в описании останется, и модель позовёт недоступный режим.
    /// Тест держит описания и маркер вместе.
    #[test]
    fn mass_mode_marker_present_in_descriptions() {
        let router = CodeIndexServer::tool_router();
        for (name, _) in MASS_MODE_PARAMS {
            // BSL-инструменты приходят из расширения — в core-роутере их нет.
            let Some(tool) = router.get(name) else {
                continue;
            };
            let desc = tool.description.as_deref().unwrap_or_default();
            assert!(
                desc.contains(MASS_MODE_MARKER),
                "описание '{name}' потеряло маркер '{MASS_MODE_MARKER}' — \
                 обрезка массового режима перестанет работать: {desc}"
            );
        }
    }

    /// M-13: у ответа пачки должно быть общее `_meta` — объединение зависимых
    /// файлов и их индексных mtime по всем элементам. Без него запись кэша не
    /// привязана ни к одному файлу и точечная инвалидация до неё не достаёт.
    #[test]
    fn mass_results_carry_merged_meta() {
        let rows = vec![
            Ok(serde_json::json!({
                "result": [{"name": "a"}],
                "_meta": {
                    "dependent_files": ["src/one.rs"],
                    "file_mtimes": {"src/one.rs": 111},
                },
            })
            .to_string()),
            Ok(serde_json::json!({
                "result": [{"name": "b"}],
                "_meta": {
                    // Второй элемент из того же файла плюс ещё один — в объединении
                    // повторов быть не должно.
                    "dependent_files": ["src/one.rs", "src/two.rs"],
                    "file_mtimes": {"src/one.rs": 111, "src/two.rs": 222},
                },
            })
            .to_string()),
            Err("storage pool: закрыт".to_string()),
        ];
        let out: serde_json::Value =
            serde_json::from_str(&mass_rows_to_results(rows)).expect("валидный JSON");

        // Порядок и состав элементов не изменились, ошибка осталась на своём месте.
        let results = out["results"].as_array().expect("массив результатов");
        assert_eq!(results.len(), 3);
        assert!(
            results[0].get("_meta").is_none(),
            "у элемента служебного поля нет"
        );
        assert_eq!(
            results[2]["error"],
            serde_json::json!("storage pool: закрыт")
        );

        // Зависимости слиты и дедуплицированы.
        assert_eq!(
            out["_meta"]["dependent_files"],
            serde_json::json!(["src/one.rs", "src/two.rs"])
        );
        assert_eq!(
            out["_meta"]["file_mtimes"]["src/one.rs"],
            serde_json::json!(111)
        );
        assert_eq!(
            out["_meta"]["file_mtimes"]["src/two.rs"],
            serde_json::json!(222)
        );
    }
}

// ── Тесты алиасов параметров ───────────────────────────────────────────────

#[cfg(test)]
mod param_alias_tests {
    use super::*;

    #[test]
    fn function_name_params_accepts_name_and_symbol_aliases() {
        // Модели часто шлют 'name' в get_callers/get_callees (путают ключ с
        // get_function). serde-alias принимает его как function_name — иначе
        // слепой вызов падал «missing field function_name» (потерянный ход).
        let by_name: FunctionNameParams =
            serde_json::from_value(serde_json::json!({"repo": "ut", "name": "ПолучитьОписаниеWS"}))
                .expect("alias 'name' должен приниматься");
        assert_eq!(by_name.function_name, "ПолучитьОписаниеWS");

        let by_symbol: FunctionNameParams = serde_json::from_value(
            serde_json::json!({"repo": "ut", "symbol": "ПолучитьОписаниеWS"}),
        )
        .expect("alias 'symbol' должен приниматься");
        assert_eq!(by_symbol.function_name, "ПолучитьОписаниеWS");

        // Канонический ключ по-прежнему работает.
        let canon: FunctionNameParams =
            serde_json::from_value(serde_json::json!({"repo": "ut", "function_name": "X"}))
                .expect("канонический ключ function_name");
        assert_eq!(canon.function_name, "X");
    }

    // ── Сведение ключей grep_code/grep_text к одному выражению ──────────────

    // Явное выражение сильнее обоих запасных ключей и не экранируется.
    #[test]
    fn regex_сильнее_query_и_pattern() {
        let got = grep_regex_from_params(
            Some(r"Функция\s+\w+".to_string()),
            Some("иначе".to_string()),
            Some("тоже иначе".to_string()),
        );
        assert_eq!(got.as_deref(), Some(r"Функция\s+\w+"));
    }

    // Пустые (и пробельные) ключи равносильны незаданным — иначе `regex: ""`
    // маскировал бы заданный `pattern`.
    #[test]
    fn пустые_ключи_считаются_незаданными() {
        assert!(grep_regex_from_params(Some("  ".into()), Some("".into()), None).is_none());
        assert!(grep_regex_from_params(None, None, None).is_none());
        let got = grep_regex_from_params(Some("".into()), None, Some("Тест".into()));
        assert_eq!(got.as_deref(), Some("(?i)Тест"));
    }

    // `pattern` — буквальная подстрока: спецсимволы экранируются, регистр не
    // учитывается. Иначе `Модуль.Метод(` падал бы на незакрытой скобке.
    #[test]
    fn pattern_экранируется_и_ищется_без_учёта_регистра() {
        let got = grep_regex_from_params(None, None, Some("Модуль.Метод(".to_string()))
            .expect("pattern даёт выражение");
        assert_eq!(got, r"(?i)Модуль\.Метод\(");
        let re = ::regex::Regex::new(&got).expect("выражение компилируется");
        assert!(re.is_match("    модуль.метод(Параметр);"));
        // Точка экранирована — произвольный символ на её месте не подходит.
        assert!(!re.is_match("МодульXМетод("));
    }

    // Ключ `pattern` доходит до разбора у обоих инструментов — иначе serde
    // отбросил бы неизвестное поле, и подсказка «укажите regex» вернулась бы
    // на осмысленном вызове.
    #[test]
    fn grep_params_принимают_pattern() {
        let code: GrepCodeParams = serde_json::from_value(
            serde_json::json!({"repo": "ut", "pattern": "ИмяФункции", "path_glob": "**/*.bsl"}),
        )
        .expect("grep_code должен принимать pattern");
        assert_eq!(code.pattern.as_deref(), Some("ИмяФункции"));
        assert!(code.regex.is_none());

        let text: GrepTextParams =
            serde_json::from_value(serde_json::json!({"repo": "ut", "pattern": "ИмяФункции"}))
                .expect("grep_text должен принимать pattern");
        assert_eq!(text.pattern.as_deref(), Some("ИмяФункции"));
    }

    // ── Синонимы ключей, которые раньше отбрасывались молча (issue #22) ─────

    // `glob` — то же, что `path_glob`: так называется фильтр у встроенного
    // поиска в ряде клиентов. Отброшенный ключ давал ответ без отбора, внешне
    // неотличимый от правильного.
    #[test]
    fn glob_принимается_как_синоним_path_glob() {
        let code: GrepCodeParams = serde_json::from_value(
            serde_json::json!({"repo": "cs", "regex": "Bootstrap", "glob": "**/Core/**"}),
        )
        .expect("grep_code должен принимать glob");
        assert_eq!(code.glob.as_deref(), Some("**/Core/**"));
        assert_eq!(
            path_glob_from_params(code.path_glob, code.glob).as_deref(),
            Some("**/Core/**")
        );

        // Заданы оба — главнее канонический ключ.
        let both: GrepCodeParams = serde_json::from_value(
            serde_json::json!({"repo": "cs", "regex": "x", "glob": "*.md", "path_glob": "src/**"}),
        )
        .expect("оба ключа принимаются");
        assert_eq!(
            path_glob_from_params(both.path_glob, both.glob).as_deref(),
            Some("src/**")
        );

        // Пустой алиас не должен маскировать канонический ключ.
        assert_eq!(
            path_glob_from_params(Some("src/**".into()), Some("  ".into())).as_deref(),
            Some("src/**")
        );

        // У grep_text тот же ключ.
        let text: GrepTextParams =
            serde_json::from_value(serde_json::json!({"repo": "cs", "glob": "**/*.md"}))
                .expect("grep_text должен принимать glob");
        assert_eq!(text.glob.as_deref(), Some("**/*.md"));
    }

    // `start_line`/`end_line` — имена встроенных инструментов чтения: без них
    // вместо строк 1-5 приходил файл целиком.
    #[test]
    fn start_line_и_end_line_сводятся_к_диапазону() {
        let p: ReadFileParams = serde_json::from_value(serde_json::json!({
            "repo": "cs", "path": "App/Program.cs", "start_line": 1, "end_line": 5
        }))
        .expect("read_file должен принимать start_line/end_line");
        assert_eq!(
            read_range_from_params(p.line_start, p.line_end, p.start_line, p.end_line),
            (Some(1), Some(5))
        );

        // Канонические ключи главнее.
        assert_eq!(
            read_range_from_params(Some(10), Some(20), Some(1), Some(5)),
            (Some(10), Some(20))
        );
    }

    // `depth` — короткое имя `max_depth` у get_call_tree: ключ принимался
    // молча, а обход шёл на дефолтной глубине.
    #[test]
    fn depth_принимается_как_синоним_max_depth() {
        let p: CallTreeParams = serde_json::from_value(
            serde_json::json!({"repo": "ut", "root": "ОбработкаПроведения", "depth": 5}),
        )
        .expect("get_call_tree должен принимать depth");
        assert_eq!(p.depth, Some(5));
        assert!(p.max_depth.is_none());
    }

    // get_callers/get_callees принимают сужение по файлу вызова.
    #[test]
    fn callers_params_принимают_path_glob() {
        let p: FunctionNameParams = serde_json::from_value(serde_json::json!({
            "repo": "cs", "function_name": "Dispose", "path_glob": "**/Api/**"
        }))
        .expect("path_glob должен приниматься");
        assert_eq!(p.path_glob.as_deref(), Some("**/Api/**"));
    }
}

// ── Нераспознанные ключи аргументов (issue #22) ───────────────────────────

#[cfg(test)]
mod unknown_params_tests {
    use super::*;

    fn server() -> CodeIndexServer {
        CodeIndexServer::with_repos(std::collections::BTreeMap::new())
    }

    fn args(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        value.as_object().cloned().expect("объект аргументов")
    }

    #[test]
    fn list_files_normalizes_aliases_with_canonical_precedence() {
        let server = server();
        let aliases = serde_json::json!({"repo":"alpha", "path_glob":"**/*.rs", "path":"src/"});
        assert!(server
            .param_diagnostics("list_files", Some(&args(aliases.clone())))
            .names
            .is_empty());
        let params: ListFilesParams = serde_json::from_value(aliases).unwrap();
        let normalized = params.normalize_pattern_alias();
        assert_eq!(normalized.pattern.as_deref(), Some("**/*.rs"));
        assert_eq!(normalized.path_prefix.as_deref(), Some("src/"));
        let params: ListFilesParams = serde_json::from_value(serde_json::json!({
            "repo":"alpha", "pattern":"a", "glob":"b", "path_glob":"c", "path_prefix":"d", "path":"e"
        }))
        .unwrap();
        let normalized = params.normalize_pattern_alias();
        assert_eq!(normalized.pattern.as_deref(), Some("a"));
        assert_eq!(normalized.path_prefix.as_deref(), Some("d"));
    }

    #[test]
    fn invalid_read_file_arguments_keep_unknown_parameter_diagnostics() {
        let server = server();
        let input = serde_json::json!({"repo": "cs", "file_path": "README.md"});
        let diagnostics = server.param_diagnostics("read_file", Some(&args(input.clone())));
        let cause = serde_json::from_value::<ReadFileParams>(input).unwrap_err();
        let message = format!("failed to deserialize parameters: {cause}");
        let error = CallToolResult::error(vec![ContentBlock::text(&message)]);
        let result = server
            .finish(&None, "read_file", Ok(error.clone()), &diagnostics)
            .unwrap();
        assert_eq!(result.is_error, Some(true));
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.starts_with(&message));
        assert!(text.contains("Используйте `path` вместо `file_path`"));
        let data = result.structured_content.unwrap();
        assert_eq!(data["unknown_params"], serde_json::json!(["file_path"]));
        assert_eq!(data["did_you_mean"]["file_path"], "path");
        assert!(data["allowed_params"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key == "path"));
        let control = server
            .finish(
                &None,
                "read_file",
                Ok(error.clone()),
                &ParamDiagnostics::default(),
            )
            .unwrap();
        assert_eq!(control, error);
    }

    #[test]
    fn search_conflict_reports_actual_precedence_and_values() {
        for tool in ["grep_code", "grep_text"] {
            for (input, key, ignored_count) in [
                (
                    serde_json::json!({"pattern": "needle", "regex": "true"}),
                    "regex",
                    1,
                ),
                (
                    serde_json::json!({"pattern": "needle", "query": "true"}),
                    "query",
                    1,
                ),
                (
                    serde_json::json!({"regex": "true", "query": "false"}),
                    "regex",
                    1,
                ),
                (
                    serde_json::json!({"pattern": "needle", "regex": "true", "query": "false"}),
                    "regex",
                    2,
                ),
                (
                    serde_json::json!({"pattern": "needle", "regex": "needle"}),
                    "regex",
                    1,
                ),
            ] {
                let diagnostics = server().param_diagnostics(tool, Some(&args(input.clone())));
                assert!(diagnostics.names.is_empty());
                let conflict = diagnostics.search_conflict.unwrap();
                assert_eq!(conflict["used"]["key"], key, "{tool}: {input}");
                assert_eq!(conflict["used"]["value"], input[key]);
                assert_eq!(conflict["used"]["value_truncated"], false);
                let ignored = conflict["ignored"].as_array().unwrap();
                assert_eq!(ignored.len(), ignored_count);
                for entry in ignored {
                    assert_ne!(entry["key"], key);
                    assert_eq!(entry["value"], input[entry["key"].as_str().unwrap()]);
                }
            }
        }
    }

    #[test]
    fn search_conflict_respects_empty_null_and_invalid_arguments() {
        for tool in ["grep_code", "grep_text"] {
            for input in [
                serde_json::json!({"pattern": "needle"}),
                serde_json::json!({"query": "true", "regex": null}),
                serde_json::json!({}),
                serde_json::json!({"pattern": "needle", "regex": true}),
            ] {
                assert!(grep_search_conflict(tool, &args(input)).is_none());
            }
            let input = args(serde_json::json!({"pattern": "needle", "regex": " \t", "query": ""}));
            assert!(grep_search_conflict(tool, &input).is_none());
        }
        assert!(grep_search_conflict(
            "list_files",
            &args(serde_json::json!({"pattern": "needle", "regex": "true"}))
        )
        .is_none());
    }

    /// У `grep_body` первым действует `pattern`; ответ называет, что не применено (#239).
    #[test]
    fn grep_body_uses_one_criterion_and_names_the_ignored_ones() {
        for (input, pattern, regex, used) in [
            (
                serde_json::json!({"pattern": "a", "regex": "b"}),
                Some("a"),
                None,
                Some("pattern"),
            ),
            (
                serde_json::json!({"pattern": "a", "query": "b"}),
                Some("a"),
                None,
                Some("pattern"),
            ),
            (
                serde_json::json!({"regex": "b", "query": "c"}),
                None,
                Some("b"),
                Some("regex"),
            ),
            (
                serde_json::json!({"pattern": "", "regex": "b"}),
                None,
                Some("b"),
                None,
            ),
            (
                serde_json::json!({"regex": " ", "query": "c"}),
                None,
                Some("c"),
                None,
            ),
            (serde_json::json!({"pattern": "a"}), Some("a"), None, None),
            (serde_json::json!({"pattern": "  "}), Some("  "), None, None),
            (serde_json::json!({}), None, None, None),
        ] {
            let text = |key: &str| input[key].as_str().map(str::to_string);
            let criterion = grep_body_criterion(text("pattern"), text("regex"), text("query"));
            assert_eq!(
                (criterion.0.as_deref(), criterion.1.as_deref()),
                (pattern, regex),
                "{input}"
            );
            let conflict = grep_search_conflict("grep_body", &args(input.clone()));
            assert_eq!(
                conflict.as_ref().and_then(|c| c["used"]["key"].as_str()),
                used,
                "{input}"
            );
        }
    }

    #[test]
    fn search_conflict_bounds_unicode_previews() {
        let conflict = grep_search_conflict(
            "grep_code",
            &args(serde_json::json!({
                "pattern": "Ж".repeat(100000), "regex": "🦀".repeat(257)
            })),
        )
        .unwrap();
        assert_eq!(
            conflict["used"]["value"].as_str().unwrap().chars().count(),
            256
        );
        assert_eq!(conflict["used"]["value_truncated"], true);
        assert_eq!(conflict["ignored"][0]["value"], "Ж".repeat(256));
        assert_eq!(conflict["ignored"][0]["value_truncated"], true);
        assert!(serde_json::to_vec(&conflict).unwrap().len() < 3000);
    }

    #[test]
    fn search_conflict_survives_repeated_delivery_and_multi_cap() {
        let server = server();
        let diagnostics = server.param_diagnostics(
            "grep_code",
            Some(&args(serde_json::json!({
                "pattern": "needle", "regex": "true", "unrecognized": true
            }))),
        );
        let source = serde_json::json!({"result": {
            "repos": [{"repo": "alpha", "status": "ok", "payload": {"result": {
                "files": {"sample.rs": [format!("1: {}", "x".repeat(10000))]}, "shown": 1
            }}}], "shown": 1, "complete": true, "truncated": false
        }});
        for _ in 0..2 {
            let result = server
                .finish_with_budget(
                    &Some("conflict".into()),
                    "grep_code",
                    Ok(CallToolResult::structured(source.clone())),
                    &diagnostics,
                    Some(5000),
                )
                .unwrap();
            assert!(serde_json::to_vec(&result).unwrap().len() <= 5000);
            let payload = synchronized_payload(&result);
            assert_eq!(
                payload["search_param_conflict"],
                *diagnostics.search_conflict.as_ref().unwrap()
            );
            assert_eq!(
                payload["unknown_params"],
                serde_json::json!(["unrecognized"])
            );
            assert_eq!(payload["result"]["truncated"], true);
        }
        // Core/router text-only ответы несут ту же диагностику, включая пустую выдачу.
        let text = CallToolResult::success(vec![ContentBlock::text("{\"result\":{\"shown\":0}}")]);
        let result = annotate_param_diagnostics(text, &diagnostics);
        let value = serde_json::to_value(result).unwrap();
        let payload: serde_json::Value =
            serde_json::from_str(value["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["search_param_conflict"]["used"]["value"], "true");
        assert_eq!(payload["result"]["shown"], 0);
    }

    fn finalization_payload() -> serde_json::Value {
        serde_json::json!({
            "result": {
                "repos": [
                    {"repo": "alpha", "status": "ok", "payload": {
                        "result": ["/α/\"quoted\"\\full.rs | rust | 1 lines | 1B"],
                        "_meta": {"dependent_files": ["/α/\"quoted\"\\full.rs"]}
                    }},
                    {"repo": "beta", "status": "ok", "payload": {
                        "result": [format!("/{}.rs | rust | 1 lines | 1B", "Ж\"\\".repeat(10000))],
                        "hint": "Сохранить это предупреждение полностью"
                    }}
                ],
                "shown": 2, "complete": true, "truncated": false
            },
            "_meta": {}
        })
    }

    fn synchronized_payload(result: &CallToolResult) -> serde_json::Value {
        let value = serde_json::to_value(result).unwrap();
        let text: serde_json::Value =
            serde_json::from_str(value["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, value["structuredContent"]);
        assert!(text.get("_meta").is_none());
        text
    }

    #[tokio::test]
    async fn multi_finalization_rejects_huge_unknown_key_after_execution() {
        let server = server();
        let mut arguments = args(serde_json::json!({
            "repos": ["alpha", "beta"], "max_response_bytes": 48000, "limit": 1
        }));
        let huge = "x".repeat(100000);
        arguments.insert(huge.clone(), serde_json::json!(true));
        let unknown = server.param_diagnostics("list_files", Some(&arguments));
        assert!(unknown.names.contains(&huge));
        let bytes = multi_repo::resolve_response_bytes(&arguments).unwrap();
        let value = server
            .execute_multi_repo(
                "list_files",
                serde_json::Value::Object(arguments),
                vec!["alpha".into(), "beta".into()],
                server.repos.load_full(),
                bytes,
            )
            .await
            .unwrap();
        let error = server
            .finish_with_budget(
                &None,
                "list_files",
                Ok(CallToolResult::structured(value)),
                &unknown,
                Some(bytes),
            )
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
        assert!(error.message.contains("диагностики неизвестных параметров"));
        assert!(!error.message.contains(&huge));
        assert!(serde_json::to_vec(&error).unwrap().len() < 1000);
    }

    #[test]
    fn multi_finalization_caps_after_unknown_warning_dedup_and_internal_cleanup() {
        let server = server();
        let unknown = server.param_diagnostics(
            "list_files",
            Some(&args(serde_json::json!({"ordinary_unknown": true}))),
        );
        let result = server
            .finish_with_budget(
                &Some("cap-session".into()),
                "list_files",
                Ok(CallToolResult::structured(finalization_payload())),
                &unknown,
                Some(5000),
            )
            .unwrap();
        assert!(serde_json::to_vec(&result).unwrap().len() <= 5000);
        let payload = synchronized_payload(&result);
        assert_eq!(
            payload["unknown_params"],
            serde_json::json!(["ordinary_unknown"])
        );
        assert!(payload["unknown_params_note"]
            .as_str()
            .unwrap()
            .contains("ordinary_unknown"));
        let groups = &payload["result"]["repos"];
        assert_eq!(groups[0]["repo"], "alpha");
        assert_eq!(groups[1]["repo"], "beta");
        assert_eq!(
            groups[0]["payload"]["result"][0],
            "/α/\"quoted\"\\full.rs | rust | 1 lines | 1B",
        );
        assert!(groups[0]["payload"].get("_meta").is_none());
        assert_eq!(
            groups[1]["warnings"]["hint"],
            "Сохранить это предупреждение полностью",
        );
        assert_eq!(payload["result"]["shown"], 1);
        assert_eq!(payload["result"]["complete"], false);
        assert_eq!(payload["result"]["truncated"], true);

        assert!(groups[1].get("payload").is_none());
        let wide_budget = serde_json::to_vec(&CallToolResult::structured(finalization_payload()))
            .unwrap()
            .len()
            + 5000;
        let repeated = server
            .finish_with_budget(
                &Some("cap-session".into()),
                "list_files",
                Ok(CallToolResult::structured(finalization_payload())),
                &unknown,
                Some(wide_budget),
            )
            .unwrap();
        assert!(serde_json::to_vec(&repeated).unwrap().len() <= wide_budget);
        let payload = synchronized_payload(&repeated);
        assert_eq!(payload["result"]["shown"], 1);
        assert_eq!(
            payload["unknown_params"],
            serde_json::json!(["ordinary_unknown"])
        );
        assert_eq!(payload["result"]["repos"].as_array().unwrap().len(), 2);
        assert_eq!(
            payload["result"]["repos"][0]["payload"]["rows_elided_already_delivered"],
            1
        );
        assert_eq!(
            payload["result"]["repos"][1]["payload"]["result"],
            finalization_payload()["result"]["repos"][1]["payload"]["result"]
        );

        let third = server
            .finish_with_budget(
                &Some("cap-session".into()),
                "list_files",
                Ok(CallToolResult::structured(finalization_payload())),
                &unknown,
                Some(wide_budget),
            )
            .unwrap();
        assert!(serde_json::to_vec(&third).unwrap().len() <= wide_budget);
        let payload = synchronized_payload(&third);
        assert_eq!(payload["result"]["shown"], 0);
        for group in payload["result"]["repos"].as_array().unwrap() {
            assert_eq!(group["payload"]["result"], serde_json::json!([]));
            assert_eq!(group["payload"]["rows_elided_already_delivered"], 1);
        }
    }

    #[test]
    fn multi_finalization_cap_error_preserves_delivery_state() {
        let server = server();
        let session = Some("failed-cap".to_string());
        let mut payload = finalization_payload();
        let old_alpha = payload["result"]["repos"][0]["payload"].clone();
        server
            .finish(
                &session,
                "list_files|alpha",
                Ok(CallToolResult::structured(old_alpha)),
                &ParamDiagnostics::default(),
            )
            .unwrap();
        payload["result"]["repos"][0]["payload"]["result"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!("new-alpha.rs"));
        let error = server
            .finish_with_budget(
                &session,
                "list_files",
                Ok(CallToolResult::structured(payload.clone())),
                &ParamDiagnostics::default(),
                Some(1),
            )
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(server.dedup.stats(), (1, 0));

        let budget = serde_json::to_vec(&CallToolResult::structured(payload.clone()))
            .unwrap()
            .len()
            + 5000;
        let delivered = server
            .finish_with_budget(
                &session,
                "list_files",
                Ok(CallToolResult::structured(payload.clone())),
                &ParamDiagnostics::default(),
                Some(budget),
            )
            .unwrap();
        assert!(serde_json::to_vec(&delivered).unwrap().len() <= budget);
        let delivered = synchronized_payload(&delivered);
        assert_eq!(delivered["result"]["shown"], 2);
        let groups = &delivered["result"]["repos"];
        assert_eq!(
            groups[0]["payload"]["result"],
            serde_json::json!(["new-alpha.rs"])
        );
        assert_eq!(groups[0]["payload"]["rows_elided_already_delivered"], 1);
        assert_eq!(
            groups[1]["payload"]["result"],
            payload["result"]["repos"][1]["payload"]["result"]
        );
        assert_eq!(server.dedup.stats(), (1, 1));

        let repeated = server
            .finish_with_budget(
                &session,
                "list_files",
                Ok(CallToolResult::structured(payload)),
                &ParamDiagnostics::default(),
                Some(budget),
            )
            .unwrap();
        let repeated = synchronized_payload(&repeated);
        assert_eq!(repeated["result"]["shown"], 0);
        assert_eq!(
            repeated["result"]["repos"][0]["payload"]["rows_elided_already_delivered"],
            2
        );
        assert_eq!(
            repeated["result"]["repos"][1]["payload"]["rows_elided_already_delivered"],
            1
        );
    }

    #[test]
    fn multi_finalization_preserves_mixed_groups_and_warnings() {
        let server = server();
        let session = Some("mixed-groups".to_string());
        let mut payload = finalization_payload();
        let annotations = serde_json::json!({
            "stale_index": {"stale": true},
            "file_annotations": {"generated.rs": {"derived": true}},
            "file_annotations_hint": "Не редактировать производный файл",
            "file_annotations_incomplete": {"complete": false}
        });
        for group in payload["result"]["repos"].as_array_mut().unwrap() {
            for (key, value) in annotations.as_object().unwrap() {
                group["payload"][key] = value.clone();
            }
        }
        let non_tabular = serde_json::json!({
            "repo": "summary", "status": "ok", "payload": {"result": {"summary": "ready"}}
        });
        let skipped =
            serde_json::json!({"repo": "skipped", "status": "skipped", "reason": "limit"});
        let error = serde_json::json!({
            "repo": "failed", "status": "error", "payload": {"result": {"error": "unavailable"}}
        });
        let groups = payload["result"]["repos"].as_array_mut().unwrap();
        groups.insert(1, non_tabular.clone());
        groups.insert(2, error.clone());
        groups.push(skipped.clone());
        payload["result"]["complete"] = serde_json::json!(false);
        payload["result"]["truncated"] = serde_json::json!(true);
        let capped = server
            .finish_with_budget(
                &session,
                "list_files",
                Ok(CallToolResult::structured(payload.clone())),
                &ParamDiagnostics::default(),
                Some(10000),
            )
            .unwrap();
        assert!(serde_json::to_vec(&capped).unwrap().len() <= 10000);
        let capped = synchronized_payload(&capped);
        let groups = &capped["result"]["repos"];
        assert_eq!(groups[1], non_tabular);
        assert_eq!(groups[2], error);
        assert_eq!(groups[4], skipped);
        assert_eq!(groups[0]["repo"], "alpha");
        assert_eq!(groups[3]["repo"], "beta");
        assert!(groups[0].get("payload").is_some());
        assert!(groups[3].get("payload").is_none());
        for (key, value) in annotations.as_object().unwrap() {
            assert_eq!(&groups[0]["payload"][key], value);
            assert_eq!(&groups[3]["warnings"][key], value);
        }
        assert_eq!(capped["result"]["shown"], 1);
        assert_eq!(capped["result"]["complete"], false);
        assert_eq!(capped["result"]["truncated"], true);

        let budget = serde_json::to_vec(&CallToolResult::structured(payload.clone()))
            .unwrap()
            .len()
            + 5000;
        let repeated = server
            .finish_with_budget(
                &session,
                "list_files",
                Ok(CallToolResult::structured(payload)),
                &ParamDiagnostics::default(),
                Some(budget),
            )
            .unwrap();
        let repeated = synchronized_payload(&repeated);
        let groups = &repeated["result"]["repos"];
        assert_eq!(groups[0]["payload"]["rows_elided_already_delivered"], 1);
        assert_eq!(groups[3]["payload"]["result"].as_array().unwrap().len(), 1);
        assert_eq!(groups[1], non_tabular);
        assert_eq!(groups[2], error);
        assert_eq!(groups[4], skipped);
    }

    #[test]
    fn multi_finalization_without_session_or_dedup_keeps_rows() {
        for (enabled, session) in [(true, None), (false, Some("disabled".to_string()))] {
            let mut server = server();
            server.dedup = Arc::new(SessionDedup::new(enabled));
            let payload = serde_json::json!({"result": {
                "repos": [{"repo": "alpha", "status": "ok", "payload": {"result": ["A"]}}],
                "shown": 1, "complete": true, "truncated": false
            }});
            for _ in 0..2 {
                let result = server
                    .finish_with_budget(
                        &session,
                        "list_files",
                        Ok(CallToolResult::structured(payload.clone())),
                        &ParamDiagnostics::default(),
                        Some(5000),
                    )
                    .unwrap();
                assert_eq!(synchronized_payload(&result), payload);
            }
            assert_eq!(server.dedup.stats(), (0, 0));
        }
    }

    /// Строки `bsl_sql` позиционные: одинаковые значения в ответах на разные
    /// запросы — разные факты, отсеивать их нельзя.
    #[test]
    fn bsl_sql_rows_of_another_query_are_not_elided() {
        let server = server();
        let session = Some("sql".to_string());
        let rows = |call: serde_json::Value| {
            let mut unknown = ParamDiagnostics::default();
            unknown.remember_call("bsl_sql", args(call));
            let payload = serde_json::json!({"result": {"columns": ["n"], "rows": [[1]]}});
            let result = server
                .finish_with_budget(
                    &session,
                    "bsl_sql|alpha",
                    Ok(CallToolResult::structured(payload)),
                    &unknown,
                    None,
                )
                .unwrap();
            synchronized_payload(&result)["result"]["rows"].clone()
        };
        let one = serde_json::json!([[1]]);
        let first = serde_json::json!({"repo": "alpha", "sql": "SELECT COUNT(*) AS n FROM a"});
        let other = serde_json::json!({"repo": "alpha", "sql": "SELECT COUNT(*) AS n FROM b"});
        let bound = serde_json::json!({"repo": "alpha", "sql": "SELECT ?1 AS n", "params": [1]});
        let rebound = serde_json::json!({"repo": "alpha", "sql": "SELECT ?1 AS n", "params": [2]});

        assert_eq!(rows(first.clone()), one);
        assert_eq!(rows(other), one, "другой запрос");
        assert_eq!(rows(bound), one);
        assert_eq!(rows(rebound), one, "другие параметры");
        // Повтор того же запроса отсеивается, предел на это не влияет.
        let mut repeated = first;
        repeated["limit"] = serde_json::json!(10);
        assert_eq!(rows(repeated), serde_json::json!([]));
    }

    #[test]
    fn multi_finalization_waits_for_delivery_commit_or_abort() {
        use std::sync::mpsc;

        for commit in [false, true] {
            let server = Arc::new(server());
            let session = Some("concurrent-finalization".to_string());
            let mut delivery = server.dedup.begin_delivery(session.as_deref());
            for (repo, row) in [("alpha", "A"), ("beta", "B")] {
                let response = CallToolResult::structured(serde_json::json!({"result": [row]}));
                delivery.process(
                    &format!("list_files|{repo}"),
                    &serde_json::to_string(&response).unwrap(),
                );
            }
            let payload = serde_json::json!({"result": {
                "repos": [
                    {"repo": "alpha", "status": "ok", "payload": {"result": ["A", "C"]}},
                    {"repo": "beta", "status": "ok", "payload": {"result": ["B"]}}
                ],
                "shown": 3, "complete": true, "truncated": false
            }});
            let (ready_tx, ready_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let other = Arc::clone(&server);
            let other_session = session.clone();
            let other_payload = payload.clone();
            let worker = std::thread::spawn(move || {
                ready_tx.send(()).unwrap();
                let result = other.finish_with_budget(
                    &other_session,
                    "list_files",
                    Ok(CallToolResult::structured(other_payload)),
                    &ParamDiagnostics::default(),
                    Some(5000),
                );
                done_tx.send(result).unwrap();
            });
            ready_rx.recv().unwrap();
            assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
            if commit {
                delivery.commit(["list_files|alpha"]);
            } else {
                drop(delivery);
            }
            let delivered = done_rx.recv().unwrap().unwrap();
            worker.join().unwrap();
            let delivered = synchronized_payload(&delivered);
            let groups = &delivered["result"]["repos"];
            assert_eq!(
                groups[0]["payload"]["result"],
                if commit {
                    serde_json::json!(["C"])
                } else {
                    serde_json::json!(["A", "C"])
                }
            );
            assert_eq!(groups[1]["payload"]["result"], serde_json::json!(["B"]));
            if commit {
                assert_eq!(groups[0]["payload"]["rows_elided_already_delivered"], 1);
            }
            let repeated = server
                .finish_with_budget(
                    &session,
                    "list_files",
                    Ok(CallToolResult::structured(payload)),
                    &ParamDiagnostics::default(),
                    Some(5000),
                )
                .unwrap();
            let repeated = synchronized_payload(&repeated);
            assert_eq!(repeated["result"]["shown"], 0);
            assert_eq!(
                repeated["result"]["repos"][0]["payload"]["rows_elided_already_delivered"],
                2
            );
            assert_eq!(
                repeated["result"]["repos"][1]["payload"]["rows_elided_already_delivered"],
                1
            );
        }
    }

    #[test]
    fn multi_and_single_share_dedup_with_original_cached_response() {
        for single_first in [false, true] {
            let server = server();
            let session = Some("shared-cache".to_string());
            let unknown = ParamDiagnostics::default();
            let original = CallToolResult::structured(serde_json::json!({
                "result": ["cached.rs"], "_meta": {}
            }));
            let key = Some("alpha|list_files|delivery-regression".to_string());
            server.maybe_cache(
                &key,
                "alpha",
                &Ok(original.clone()),
                server.cache.epoch("alpha"),
            );
            let cache_key = key.as_deref().unwrap();
            let cached = server.cache.get(cache_key).unwrap();
            let from_cache: CallToolResult = serde_json::from_str(&cached).unwrap();
            assert_eq!(
                serde_json::to_value(&from_cache).unwrap(),
                serde_json::to_value(&original).unwrap()
            );
            let multi_payload = serde_json::json!({"result": {
                "repos": [{
                    "repo": "alpha", "status": "ok",
                    "payload": {"result": ["cached.rs"], "_meta": {}}
                }],
                "shown": 1, "complete": true, "truncated": false
            }});
            if single_first {
                let single = server
                    .finish(
                        &session,
                        "list_files|alpha",
                        Ok(from_cache.clone()),
                        &unknown,
                    )
                    .unwrap();
                assert_eq!(
                    synchronized_payload(&single)["result"],
                    serde_json::json!(["cached.rs"])
                );
            }
            let multi = server
                .finish_with_budget(
                    &session,
                    "list_files",
                    Ok(CallToolResult::structured(multi_payload)),
                    &unknown,
                    Some(5000),
                )
                .unwrap();
            let multi = synchronized_payload(&multi);
            assert_eq!(multi["result"]["shown"], usize::from(!single_first));
            if single_first {
                assert_eq!(
                    multi["result"]["repos"][0]["payload"]["rows_elided_already_delivered"],
                    1
                );
            } else {
                assert_eq!(
                    multi["result"]["repos"][0]["payload"]["result"],
                    serde_json::json!(["cached.rs"])
                );
            }
            let single = server
                .finish(&session, "list_files|alpha", Ok(from_cache), &unknown)
                .unwrap();
            let single = synchronized_payload(&single);
            assert_eq!(single["result"], serde_json::json!([]));
            assert_eq!(single["rows_elided_already_delivered"], 1);
            assert_eq!(server.cache.get(cache_key).unwrap(), cached);
        }
    }

    #[test]
    fn bsl_graph_cache_is_invalidated_by_changes_outside_the_answer() {
        let entry = |language: &str| RepoEntry {
            root_path: None,
            storage: None,
            ip: LEGACY_OWN_IP.to_string(),
            port: crate::federation::client::DEFAULT_REMOTE_PORT,
            is_local: true,
            language: Some(language.to_string()),
            processor: None,
            git_config: RepoGitConfig::default(),
        };
        let server = CodeIndexServer::with_repos(std::collections::BTreeMap::from([
            ("bsl".to_string(), entry("bsl")),
            ("rust".to_string(), entry("rust")),
        ]));
        let caller = "CommonModules/Caller/Ext/Module.bsl";
        let callee = "CommonModules/Callee/Ext/Module.bsl";
        let result = Ok(CallToolResult::structured(serde_json::json!({
            "result": ["qualified call"],
            "_meta": {"dependent_files": [caller]}
        })));
        for repo in ["bsl", "rust"] {
            for tool in ["get_callers", "get_call_tree", "find_path", "get_callees"] {
                let key = Some(format!("{repo}|{tool}|example"));
                server.maybe_cache(&key, repo, &result, server.cache.epoch(repo));
                assert!(server.cache.get(key.as_deref().unwrap()).is_some());
            }
        }
        server.cache.mark_dirty("bsl", &[(callee.to_string(), 2)]);
        server.cache.invalidate_files("bsl", &[callee.to_string()]);
        for tool in ["get_callers", "get_call_tree", "find_path"] {
            assert!(server.cache.get(&format!("bsl|{tool}|example")).is_none());
            assert!(server.cache.get(&format!("rust|{tool}|example")).is_some());
        }
        assert!(server.cache.get("bsl|get_callees|example").is_some());
    }

    /// Поиск по всей базе зависит от каждого файла: список имён в кэше не хранится, а
    /// ответ сносит любая правка репозитория.
    #[test]
    fn answer_over_many_files_is_cached_without_their_names() {
        let server = CodeIndexServer::with_repos(Default::default());
        let answer = |files: usize| {
            let files: Vec<String> = (0..files).map(|i| format!("src/f{i}.py")).collect();
            let mtimes: serde_json::Map<String, serde_json::Value> =
                files.iter().map(|f| (f.clone(), 1.into())).collect();
            let meta = serde_json::json!({"dependent_files": files, "file_mtimes": mtimes});
            Ok(CallToolResult::structured(
                serde_json::json!({"result": ["found"], "_meta": meta}),
            ))
        };
        let put = |key: &str, files: usize| {
            let epoch = server.cache.epoch("r");
            server.maybe_cache(&Some(key.to_string()), "r", &answer(files), epoch);
            server.cache.get(key).map(|payload| payload.to_string())
        };
        let (wide, narrow) = ("r|grep_code|wide", "r|grep_code|narrow");
        let payload = put(wide, MAX_TRACKED_FILES + 1).unwrap();
        assert!(payload.contains("found") && !payload.contains("src/f0.py"));
        assert!(put(narrow, MAX_TRACKED_FILES)
            .unwrap()
            .contains("src/f0.py"));

        // Файла нет ни в одном из ответов: он мог появиться и попасть бы в поиск.
        server
            .cache
            .mark_dirty("r", &[("src/new.py".to_string(), 2)]);
        assert!(server.cache.get(wide).is_none());
        assert!(server.cache.get(narrow).is_some());
        // Пока индекс не догнал правку файла из ответа, ответ в кэш не попадает.
        server
            .cache
            .mark_dirty("r", &[("src/f0.py".to_string(), 2)]);
        assert!(put(wide, MAX_TRACKED_FILES + 1).is_none());
        server
            .cache
            .invalidate_files("r", &["src/f0.py".to_string()]);
        assert!(put(wide, MAX_TRACKED_FILES + 1).is_some());
        server
            .cache
            .invalidate_files("r", &["src/other.py".to_string()]);
        assert!(server.cache.get(wide).is_none());
    }

    #[test]
    fn multi_finalization_preserves_normal_response_and_rejects_tiny_budget() {
        let server = server();
        let payload = serde_json::json!({"result": {
            "repos": [{"repo": "alpha", "status": "ok", "payload": {"result": ["complete.rs"]}}],
            "shown": 1, "complete": true, "truncated": false
        }});
        let normal = server
            .finish_with_budget(
                &None,
                "list_files",
                Ok(CallToolResult::structured(payload.clone())),
                &ParamDiagnostics::default(),
                Some(48000),
            )
            .unwrap();
        assert_eq!(synchronized_payload(&normal), payload);
        let error = server
            .finish_with_budget(
                &None,
                "list_files",
                Ok(CallToolResult::structured(payload)),
                &ParamDiagnostics::default(),
                Some(1),
            )
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    }

    // Ключ вне схемы инструмента попадает в список нераспознанных, ключи схемы
    // — нет: схема ядра порождается из params-структуры и потому полна.
    #[test]
    fn неизвестный_ключ_отличается_от_известного() {
        let unknown = server().param_diagnostics(
            "grep_code",
            Some(&args(serde_json::json!({
                "repo": "cs", "regex": "Bootstrap", "file_pattern": "**/Core/**"
            }))),
        );
        assert_eq!(unknown.names, vec!["file_pattern".to_string()]);
        assert!(
            unknown.allowed.iter().any(|k| k == "path_glob"),
            "допустимые ключи перечислены: {:?}",
            unknown.allowed
        );

        // Синоним, объявленный полем структуры, — уже «известный» ключ.
        let known = server().param_diagnostics(
            "grep_code",
            Some(&args(
                serde_json::json!({"repo": "cs", "regex": "x", "glob": "**/Core/**"}),
            )),
        );
        assert!(known.names.is_empty());
    }

    // Ответ получает и список ключей, и примечание с допустимыми — в форме
    // core-tool (вложенный JSON в content[*].text).
    #[test]
    fn ответ_несёт_неизвестные_ключи_и_допустимые() {
        let unknown = server().param_diagnostics(
            "read_file",
            Some(&args(
                serde_json::json!({"repo": "cs", "path": "a.cs", "line_from": 1}),
            )),
        );
        assert_eq!(unknown.names, vec!["line_from".to_string()]);

        let inner = serde_json::json!({"result": {"content": "…"}, "_meta": {}});
        let res: CallToolResult = serde_json::from_value(serde_json::json!({
            "content": [{"type": "text", "text": inner.to_string()}],
        }))
        .expect("CallToolResult из JSON");

        let patched = annotate_param_diagnostics(res, &unknown);
        let value = serde_json::to_value(&patched).expect("сериализация ответа");
        let text = value["content"][0]["text"]
            .as_str()
            .expect("текстовый ответ");
        let parsed: serde_json::Value = serde_json::from_str(text).expect("валидный JSON");
        assert_eq!(
            parsed["unknown_params"],
            serde_json::json!(["line_from"]),
            "ключ назван в ответе"
        );
        let note = parsed["unknown_params_note"].as_str().expect("примечание");
        assert!(note.contains("line_from"), "примечание: {note}");
        assert!(note.contains("line_start"), "допустимые ключи: {note}");
        assert!(note.contains("start_line"), "синоним тоже допустим: {note}");
        // Данные ответа не потеряны.
        assert_eq!(parsed["result"]["content"], serde_json::json!("…"));
    }

    // Корректный вызов предупреждения не получает: поле не должно появляться
    // на каждом ответе.
    #[test]
    fn корректный_вызов_предупреждения_не_получает() {
        let unknown = server().param_diagnostics(
            "read_file",
            Some(&args(serde_json::json!({
                "repo": "cs", "path": "a.cs", "line_start": 1, "line_end": 5
            }))),
        );
        assert!(unknown.names.is_empty());

        let res: CallToolResult = serde_json::from_value(serde_json::json!({
            "content": [{"type": "text", "text": "{\"result\": []}"}],
        }))
        .expect("CallToolResult из JSON");
        let before = serde_json::to_value(&res).unwrap();
        let after = serde_json::to_value(annotate_param_diagnostics(res, &unknown)).unwrap();
        assert_eq!(before, after);
    }

    // Готовый вызов следующей страницы повторяет только действующие параметры.
    #[test]
    fn next_call_drops_unknown_keys() {
        let mut unknown = ParamDiagnostics {
            names: vec!["junk".to_string()],
            ..Default::default()
        };
        let args = serde_json::json!({"repo": "r", "query": "q", "junk": "x"});
        unknown.remember_call("search_text", args.as_object().unwrap().clone());
        let page = serde_json::json!({
            "result": [1],
            "page": {"offset": 0, "shown": 1, "has_more": true, "next_offset": 1},
        });
        let answer = annotate_page(CallToolResult::structured(page), &unknown);
        assert_eq!(
            answer.structured_content.unwrap()["page"]["next_call"],
            "search_text(repo='r', query='q', offset=1)"
        );
    }

    // #232: ответ узла 1.28.0 без страниц и без offset всё равно проверяется на path.
    #[test]
    fn imports_path_ignored_by_an_older_node_is_refused() {
        let rows = r#"{"result":[{"module":"json","line":1}]}"#;
        let answer = |args: serde_json::Value, remote: bool| {
            let mut unknown = ParamDiagnostics {
                remote,
                ..Default::default()
            };
            unknown.remember_call("get_imports", args.as_object().unwrap().clone());
            let sent = CallToolResult::success(vec![ContentBlock::text(rows)]);
            let value = serde_json::to_value(annotate_page(sent, &unknown)).unwrap();
            value["content"][0]["text"].as_str().unwrap().to_string()
        };
        let both = serde_json::json!({"repo": "r", "module": "json", "path": "a.py"});
        let refused = answer(both.clone(), true);
        assert!(refused.contains("1.29.0"), "{refused}");
        assert_eq!(answer(both, false), rows);
        let module = serde_json::json!({"repo": "r", "module": "json"});
        assert_eq!(answer(module, true), rows);
    }

    // Ответ не в форме JSON (или вообще текст) правкой не ломается.
    #[test]
    fn не_json_ответ_проходит_без_изменений() {
        let unknown = ParamDiagnostics {
            names: vec!["junk".to_string()],
            allowed: vec!["repo".to_string()],
            ..Default::default()
        };
        let res: CallToolResult = serde_json::from_value(serde_json::json!({
            "content": [{"type": "text", "text": "не json"}],
        }))
        .expect("CallToolResult из JSON");
        let value = serde_json::to_value(annotate_param_diagnostics(res, &unknown)).unwrap();
        assert_eq!(value["content"][0]["text"], serde_json::json!("не json"));
    }
}

// ── Тесты conditional registration ────────────────────────────────────────

#[cfg(test)]
mod conditional_registration_tests {
    use super::*;
    use crate::extension::{LanguageProcessor, ToolContext};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc as StdArc;

    /// Минимальный фейк-tool — только то, что нужно реестру и сборщику
    /// `collect_extension_tools`. `execute` возвращает пустой JSON.
    struct FakeBslTool;
    impl IndexTool for FakeBslTool {
        fn name(&self) -> &str {
            "fake_bsl_tool"
        }
        fn description(&self) -> &str {
            "test"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        fn applicable_languages(&self) -> Option<&'static [&'static str]> {
            Some(&["bsl"])
        }
        fn execute<'a>(
            &'a self,
            _args: serde_json::Value,
            _ctx: ToolContext<'a>,
        ) -> Pin<Box<dyn Future<Output = serde_json::Value> + Send + 'a>> {
            Box::pin(async { serde_json::json!({}) })
        }
    }

    /// Фейковый процессор языка `bsl`, отдающий один фиктивный tool.
    struct FakeBslProcessor;
    impl LanguageProcessor for FakeBslProcessor {
        fn name(&self) -> &str {
            "bsl"
        }
        fn additional_tools(&self) -> Vec<StdArc<dyn IndexTool>> {
            vec![StdArc::new(FakeBslTool)]
        }
    }

    fn dummy_repo(language: Option<&str>) -> RepoEntry {
        RepoEntry {
            root_path: None,
            storage: None,
            ip: LEGACY_OWN_IP.to_string(),
            port: crate::federation::client::DEFAULT_REMOTE_PORT,
            is_local: false,
            language: language.map(String::from),
            processor: None,
            git_config: RepoGitConfig::default(),
        }
    }

    #[test]
    fn no_active_languages_means_no_extension_tools() {
        let mut repos = BTreeMap::new();
        repos.insert("a".to_string(), dummy_repo(Some("python")));

        let mut reg = ProcessorRegistry::new();
        reg.register(StdArc::new(FakeBslProcessor));

        let server = CodeIndexServer::with_repos_and_registry(repos, reg);
        // bsl не активен (есть только python-репо), tools нет.
        assert!(server
            .active_language_names()
            .contains(&"python".to_string()));
        assert_eq!(server.extension_tools_count(), 0);
    }

    #[test]
    fn bsl_repo_activates_bsl_extension_tools() {
        let mut repos = BTreeMap::new();
        repos.insert("ut".to_string(), dummy_repo(Some("bsl")));
        repos.insert("py".to_string(), dummy_repo(Some("python")));

        let mut reg = ProcessorRegistry::new();
        reg.register(StdArc::new(FakeBslProcessor));

        let server = CodeIndexServer::with_repos_and_registry(repos, reg);
        // Активен и bsl, и python.
        let names = server.active_language_names();
        assert!(names.contains(&"bsl".to_string()));
        assert!(names.contains(&"python".to_string()));
        // BSL-процессор отдал один tool, python-процессора в реестре нет.
        assert_eq!(server.extension_tools_count(), 1);
        let snapshot = server.extension_tools.load();
        assert_eq!(snapshot[0].name(), "fake_bsl_tool");
    }

    #[test]
    fn legacy_constructor_has_no_extension_tools() {
        let mut repos = BTreeMap::new();
        // language=None — старый путь до auto-detect.
        repos.insert("ut".to_string(), dummy_repo(None));
        let server = CodeIndexServer::with_repos(repos);
        assert!(server.active_language_names().is_empty());
        assert_eq!(server.extension_tools_count(), 0);
    }

    #[test]
    fn extension_tool_to_rmcp_carries_name_and_schema() {
        let tool = FakeBslTool;
        let rmcp_tool = extension_tool_to_rmcp(&tool);
        assert_eq!(rmcp_tool.name, "fake_bsl_tool");
        assert_eq!(
            rmcp_tool.description.as_deref(),
            Some("test"),
            "description должен быть проброшен"
        );
    }

    #[test]
    fn extension_tool_to_rmcp_marks_read_only() {
        let rmcp_tool = extension_tool_to_rmcp(&FakeBslTool);
        let hint = rmcp_tool.annotations.and_then(|a| a.read_only_hint);
        assert_eq!(hint, Some(true), "extension-tool должен нести readOnlyHint");
    }

    #[test]
    fn core_tools_are_marked_read_only() {
        let server = CodeIndexServer::with_repos(BTreeMap::new());
        let tools = server.tool_router.list_all();
        assert!(!tools.is_empty());
        for tool in tools {
            let hint = tool.annotations.as_ref().and_then(|a| a.read_only_hint);
            assert_eq!(hint, Some(true), "'{}' без readOnlyHint", tool.name);
        }
    }

    #[test]
    fn get_tool_finds_extension_by_name() {
        // Серверу даётся фейковый bsl-процессор; его tool должен быть
        // доступен через `get_tool` наравне с core-tools.
        let mut repos = BTreeMap::new();
        repos.insert("ut".to_string(), dummy_repo(Some("bsl")));

        let mut reg = ProcessorRegistry::new();
        reg.register(StdArc::new(FakeBslProcessor));

        let server = CodeIndexServer::with_repos_and_registry(repos, reg);
        let tool = server.get_tool("fake_bsl_tool");
        assert!(tool.is_some(), "extension-tool должен находиться по имени");

        // Несуществующее имя — None.
        assert!(server.get_tool("does_not_exist").is_none());

        // Core-tool тоже должен находиться через тот же API
        // (один из жёстко прописанных core-tools).
        assert!(
            server.get_tool("search_function").is_some(),
            "core-tool search_function должен оставаться доступным"
        );
    }

    #[tokio::test]
    async fn reload_extensions_swaps_active_languages_and_tools() {
        // Старт: bsl-репо не объявлен (только python).
        let mut repos = BTreeMap::new();
        repos.insert("py".to_string(), dummy_repo(Some("python")));

        let mut reg = ProcessorRegistry::new();
        reg.register(StdArc::new(FakeBslProcessor));

        let server = CodeIndexServer::with_repos_and_registry(repos, reg);
        assert_eq!(server.extension_tools_count(), 0);

        // Имитация file-watch'а: пришёл новый набор активных языков,
        // включая bsl.
        let mut new_set = BTreeSet::new();
        new_set.insert("python".to_string());
        new_set.insert("bsl".to_string());
        server.reload_extensions(new_set).await;

        assert!(server.active_language_names().contains(&"bsl".to_string()));
        assert_eq!(
            server.extension_tools_count(),
            1,
            "после rebuild bsl-tool должен появиться"
        );

        // Возврат к узкому набору — bsl-tool должен исчезнуть.
        let mut shrunk = BTreeSet::new();
        shrunk.insert("python".to_string());
        server.reload_extensions(shrunk).await;
        assert_eq!(server.extension_tools_count(), 0);
    }
}

// ── Тесты политики кэширования (M-7, 0.49.4) ──────────────────────────────

#[cfg(test)]
mod cache_policy_tests {
    use super::{extract_inner_value, is_cacheable_tool, is_transient_failure};
    use serde_json::json;

    /// Служебные отказы отдаются УСПЕШНЫМ результатом, поэтому распознаём их по
    /// телу: `ToolUnavailable` по полю `status`, ошибки инструментов — по `error`.
    #[test]
    fn transient_failures_are_recognized() {
        for status in [
            "not_started",
            "indexing",
            "error",
            "daemon_offline",
            "unknown_repo",
        ] {
            let v = json!({ "status": status, "message": "..." });
            assert!(is_transient_failure(&v), "статус {status} — отказ");
        }
        // Ответ инструмента об ошибке.
        assert!(is_transient_failure(
            &json!({ "error": "Файл 'x' не найден" })
        ));
    }

    /// Нормальные ответы под правило не подпадают — иначе кэш перестанет работать.
    #[test]
    fn normal_responses_are_not_failures() {
        // Обычная обёртка данных.
        assert!(!is_transient_failure(&json!({ "result": [1, 2, 3] })));
        // Пустой результат — это данные, а не отказ (для него отдельное правило —
        // короткий срок хранения, а не отказ от кэширования).
        assert!(!is_transient_failure(
            &json!({ "result": [], "hint": "0 совпадений" })
        ));
        // Поле status со значением вне списка отказов.
        assert!(!is_transient_failure(
            &json!({ "result": {}, "status": "ok" })
        ));
        // Плоский ответ stat_file.
        assert!(!is_transient_failure(
            &json!({ "path": "a.rs", "exists": true })
        ));
    }

    /// Содержательная часть достаётся из всех трёх форм ответа.
    #[test]
    fn inner_value_extracted_from_three_shapes() {
        // 1) MCP: вложенный JSON в content[*].text
        let inner = json!({ "status": "daemon_offline", "message": "демон не доступен" });
        let mcp = json!({ "content": [{ "type": "text", "text": inner.to_string() }] }).to_string();
        assert!(is_transient_failure(&extract_inner_value(&mcp).unwrap()));

        // 2) structuredContent
        let sc = json!({
            "content": [],
            "structuredContent": { "error": "storage pool: закрыт" }
        })
        .to_string();
        assert!(is_transient_failure(&extract_inner_value(&sc).unwrap()));

        // 3) плоский объект верхнего уровня
        let top = json!({ "status": "indexing", "progress": 0.5 }).to_string();
        assert!(is_transient_failure(&extract_inner_value(&top).unwrap()));

        // Не JSON — None, вызывающая сторона просто не применяет правило.
        assert!(extract_inner_value("не json").is_none());
    }

    /// `stat_file` объявлен некэшируемым в комментарии кода, но в списке его не
    /// было — метаданные файла залипали на весь срок хранения.
    #[test]
    fn stat_file_is_not_cacheable() {
        assert!(!is_cacheable_tool("stat_file"));
        assert!(!is_cacheable_tool("health"));
        assert!(!is_cacheable_tool("get_stats"));
        // Git-слой меняется вместе с репозиторием, а не с файлами индекса.
        assert!(!is_cacheable_tool("git_log"));
        assert!(!is_cacheable_tool("git_changed_files"));
        assert!(!is_cacheable_tool("git_changed_functions"));
        assert!(!is_cacheable_tool("git_changes_by_object"));
        assert!(!is_cacheable_tool("git_diff"));
        assert!(!is_cacheable_tool("git_show_file"));
        // Инструменты данных кэшируются как прежде.
        assert!(!is_cacheable_tool("get_function"));
        assert!(!is_cacheable_tool("get_object_structure"));
        assert!(!is_cacheable_tool("get_object_profile"));
        assert!(is_cacheable_tool("grep_code"));
    }
}

#[cfg(test)]
mod strip_meta_tests {
    use super::{extract_meta_obj, meta_dependent_files, strip_meta};
    use serde_json::json;

    // MCP-форма: `_meta` во вложенном JSON content[*].text — должен сняться,
    // `result` сохраниться.
    #[test]
    fn strips_meta_from_mcp_content_text() {
        let inner = json!({"result": [1, 2, 3], "_meta": {"dependent_files": ["a.bsl"]}});
        let payload = json!({
            "content": [{"type": "text", "text": inner.to_string()}]
        })
        .to_string();
        let (out, changed) = strip_meta(&payload);
        assert!(changed, "_meta должен быть снят");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let text = v["content"][0]["text"].as_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
        assert!(
            parsed.get("_meta").is_none(),
            "_meta остался во вложенном JSON"
        );
        assert_eq!(
            parsed["result"],
            json!([1, 2, 3]),
            "result должен сохраниться"
        );
    }

    // structuredContent-форма (rmcp structured output, extension-tools): `_meta`
    // дублируется здесь — тоже снимаем (ловилось на живом get_object_structure).
    #[test]
    fn strips_meta_from_structured_content() {
        let payload = json!({
            "content": [{"type": "text", "text": "{\"result\":{}}"}],
            "structuredContent": {"result": {"full_name": "Catalog.X"}, "_meta": {"dependent_files": []}}
        })
        .to_string();
        let (out, changed) = strip_meta(&payload);
        assert!(changed);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["structuredContent"].get("_meta").is_none());
        assert_eq!(v["structuredContent"]["result"]["full_name"], "Catalog.X");
    }

    // Top-level форма (non-MCP): `_meta` рядом с `result`.
    #[test]
    fn strips_top_level_meta() {
        let payload = json!({"result": [], "_meta": {"dependent_files": ["x"]}}).to_string();
        let (out, changed) = strip_meta(&payload);
        assert!(changed);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v.get("_meta").is_none());
    }

    // Нет `_meta` → payload не меняется (changed=false), без лишней пересборки.
    #[test]
    fn no_meta_is_unchanged() {
        let payload =
            json!({"content": [{"type": "text", "text": "{\"result\":[1]}"}]}).to_string();
        let (out, changed) = strip_meta(&payload);
        assert!(!changed, "без _meta changed должен быть false");
        assert_eq!(out, payload);
    }

    // Невалидный JSON → возвращаем как есть, не паникуем.
    #[test]
    fn invalid_json_is_passthrough() {
        let (out, changed) = strip_meta("не json");
        assert!(!changed);
        assert_eq!(out, "не json");
    }

    // extract_meta_obj достаёт _meta из всех трёх форм.
    #[test]
    fn extract_meta_obj_three_forms() {
        // 1) MCP content[*].text (вложенный JSON)
        let inner = json!({"result": [1], "_meta": {"file_mtimes": {"a.bsl": 100}}});
        let mcp = json!({"content": [{"type": "text", "text": inner.to_string()}]}).to_string();
        let m = extract_meta_obj(&mcp).expect("content-form _meta");
        assert_eq!(m["file_mtimes"]["a.bsl"], 100);

        // 2) structuredContent._meta
        let sc = json!({
            "content": [{"type": "text", "text": "{\"result\":{}}"}],
            "structuredContent": {"result": {}, "_meta": {"file_mtimes": {"b.bsl": 200}}}
        })
        .to_string();
        let m = extract_meta_obj(&sc).expect("structuredContent _meta");
        assert_eq!(m["file_mtimes"]["b.bsl"], 200);

        // 3) top-level _meta
        let top = json!({"result": [], "_meta": {"file_mtimes": {"c.bsl": 300}}}).to_string();
        let m = extract_meta_obj(&top).expect("top-level _meta");
        assert_eq!(m["file_mtimes"]["c.bsl"], 300);

        // нет _meta → None
        assert!(extract_meta_obj("{\"content\":[]}").is_none());
        assert!(extract_meta_obj("не json").is_none());
    }

    // meta_dependent_files читает список файлов-источников.
    #[test]
    fn meta_dependent_files_reads_list() {
        let meta = json!({"dependent_files": ["src/X.bsl", "src/Y.bsl"], "file_mtimes": {}});
        let deps = meta_dependent_files(&meta);
        assert_eq!(deps, vec!["src/X.bsl".to_string(), "src/Y.bsl".to_string()]);
        // нет поля → пусто
        assert!(meta_dependent_files(&json!({})).is_empty());
    }
}

// ── Тесты параметра `repo` по умолчанию ([mcp].default_repo, задача №10) ─────

#[cfg(test)]
mod default_repo_tests {
    use super::*;
    use std::borrow::Cow;

    fn remote_entry(ip: &str) -> RepoEntry {
        RepoEntry {
            root_path: None,
            storage: None,
            ip: ip.to_string(),
            port: crate::federation::client::DEFAULT_REMOTE_PORT,
            is_local: false,
            language: None,
            processor: None,
            git_config: RepoGitConfig::default(),
        }
    }

    fn server_with_aliases(names: &[&str]) -> CodeIndexServer {
        let map: BTreeMap<String, RepoEntry> = names
            .iter()
            .enumerate()
            .map(|(i, a)| (a.to_string(), remote_entry(&format!("192.0.2.{}", i + 1))))
            .collect();
        CodeIndexServer::with_repos(map)
    }

    fn aliases(n: usize) -> Vec<String> {
        (1..=n).map(|i| format!("repo{}", i)).collect()
    }

    /// Инструмент с обязательным `repo` (как у core-tools: `repo: String`).
    fn tool_with_repo(required: bool) -> Tool {
        let required_list = if required {
            serde_json::json!(["repo", "query"])
        } else {
            serde_json::json!(["query"])
        };
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "repo": {"type": "string", "description": "старое описание"},
                "query": {"type": "string"}
            },
            "required": required_list
        });
        let map = match schema {
            serde_json::Value::Object(m) => m,
            _ => unreachable!(),
        };
        let mut tool = Tool::default();
        tool.name = Cow::Owned("grep_code".to_string());
        tool.description = Some(Cow::Owned("описание".to_string()));
        tool.input_schema = Arc::new(map);
        tool
    }

    fn required_of(tool: &Tool) -> Vec<String> {
        let schema: &serde_json::Map<String, serde_json::Value> = &tool.input_schema;
        schema["required"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn description_of_repo(tool: &Tool) -> String {
        let schema: &serde_json::Map<String, serde_json::Value> = &tool.input_schema;
        schema["properties"]["repo"]["description"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn single_repo_is_used_as_default() {
        let server = server_with_aliases(&["only"]);
        assert_eq!(server.effective_default_repo().as_deref(), Some("only"));
    }

    #[test]
    fn two_repos_without_setting_yield_none() {
        let server = server_with_aliases(&["a", "b"]);
        assert!(
            server.effective_default_repo().is_none(),
            "при нескольких репо без настройки угадывать нельзя"
        );
    }

    #[test]
    fn configured_alias_wins() {
        let server = server_with_aliases(&["a", "b"]).apply_default_repo(Some("b"));
        assert_eq!(server.effective_default_repo().as_deref(), Some("b"));
    }

    #[test]
    fn unknown_alias_with_two_repos_yields_none() {
        let server = server_with_aliases(&["a", "b"]).apply_default_repo(Some("zzz"));
        assert!(server.effective_default_repo().is_none());
    }

    #[test]
    fn unknown_alias_with_single_repo_falls_back_to_it() {
        let server = server_with_aliases(&["only"]).apply_default_repo(Some("zzz"));
        assert_eq!(server.effective_default_repo().as_deref(), Some("only"));
    }

    #[test]
    fn empty_alias_is_treated_as_absent() {
        let server = server_with_aliases(&["a", "b"]).apply_default_repo(Some("   "));
        assert!(server.default_repo.is_none());
        assert!(server.effective_default_repo().is_none());
    }

    #[test]
    fn format_repo_list_joins_short_lists() {
        let list = aliases(20);
        let text = format_repo_list(&list);
        assert_eq!(text, list.join(", "));
        assert!(!text.contains("и ещё"));
    }

    #[test]
    fn format_repo_list_shortens_long_lists() {
        let list = aliases(25);
        let text = format_repo_list(&list);
        assert!(text.contains(&list[19]), "20-й алиас ещё виден: {}", text);
        assert!(!text.contains(&list[20]), "21-й уже скрыт: {}", text);
        assert!(text.contains("и ещё 5"), "хвост: {}", text);
        assert!(text.contains("get_stats"), "подсказка: {}", text);
    }

    #[test]
    fn missing_repo_message_lists_aliases() {
        let msg = missing_repo_message(&["ut".to_string(), "bp".to_string()]);
        assert!(msg.contains("ut"), "текст: {}", msg);
        assert!(msg.contains("bp"), "текст: {}", msg);
        assert!(msg.contains("default_repo"), "текст: {}", msg);
    }

    #[test]
    fn annotate_with_default_drops_repo_from_required() {
        let mut tool = tool_with_repo(true);
        annotate_repo_param(&mut tool, &["ut".to_string(), "bp".to_string()], Some("ut"));
        let required = required_of(&tool);
        assert!(!required.contains(&"repo".to_string()), "{:?}", required);
        assert!(required.contains(&"query".to_string()), "{:?}", required);
        let desc = description_of_repo(&tool);
        assert!(desc.contains("'ut'"), "описание: {}", desc);
        assert!(desc.contains("ut, bp"), "описание: {}", desc);
    }

    #[test]
    fn annotate_without_default_keeps_repo_required() {
        let mut tool = tool_with_repo(true);
        annotate_repo_param(&mut tool, &["ut".to_string()], None);
        let required = required_of(&tool);
        assert!(required.contains(&"repo".to_string()), "{:?}", required);
        let desc = description_of_repo(&tool);
        assert!(desc.starts_with("ОБЯЗАТЕЛЕН"), "описание: {}", desc);
        assert!(desc.contains("ut"), "описание: {}", desc);
    }

    #[test]
    fn multi_repo_search_schemas_use_plain_selectors() {
        for server in [
            server_with_aliases(&["a", "b"]),
            server_with_aliases(&["a"]),
        ] {
            for name in multi_repo::MULTI_REPO_TOOLS {
                let tool = if name == "get_object_structure" {
                    let mut extension = tool_with_repo(true);
                    extension.name = name.into();
                    server.effective_search_schema(extension)
                } else {
                    server.get_tool(name).unwrap()
                };
                let schema = tool.input_schema.as_ref();
                for keyword in ["not", "anyOf", "oneOf"] {
                    assert!(!schema.contains_key(keyword), "{name}: {keyword}");
                }
                assert_eq!(schema["properties"]["repo"]["type"], "string");
                assert_eq!(schema["properties"]["repos"]["type"], "array");
                assert!(!required_of(&tool)
                    .iter()
                    .any(|key| key == "repo" || key == "repos"));
                assert!(schema["description"]
                    .as_str()
                    .unwrap()
                    .contains("либо repo, либо repos"));
            }
        }
    }

    #[test]
    fn tool_accepts_repo_only_for_required_repo() {
        let server = server_with_aliases(&["only"]);
        assert!(server.tool_accepts_repo("grep_code"));
        assert!(
            !server.tool_accepts_repo("get_stats"),
            "у get_stats `repo` опционален — подстановка ему не нужна"
        );
        assert!(!server.tool_accepts_repo("health"));
        assert!(!server.tool_accepts_repo("no_such_tool"));
    }

    #[test]
    fn repo_param_present_rejects_null_and_empty() {
        assert!(!repo_param_present(&None));
        let mut args = serde_json::Map::new();
        args.insert("repo".to_string(), serde_json::Value::Null);
        assert!(!repo_param_present(&Some(args.clone())));
        args.insert("repo".to_string(), serde_json::Value::String(String::new()));
        assert!(!repo_param_present(&Some(args.clone())));
        args.insert(
            "repo".to_string(),
            serde_json::Value::String("ut".to_string()),
        );
        assert!(repo_param_present(&Some(args)));
    }
}

// ── Тесты предела времени на вызов инструмента ([mcp].tool_timeout_sec) ────

#[cfg(test)]
mod tool_timeout_tests {
    use super::*;
    use std::time::Instant;

    #[tokio::test]
    async fn expires_on_slow_future() {
        let start = Instant::now();
        let r = with_tool_timeout(Some(Duration::from_millis(50)), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            7
        })
        .await;
        assert_eq!(r, Err(Duration::from_millis(50)));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "предел сработал раньше, чем завершилось будущее"
        );
    }

    #[tokio::test]
    async fn instant_future_yields_value() {
        let r = with_tool_timeout(Some(Duration::from_millis(50)), async { 42 }).await;
        assert_eq!(r, Ok(42));
    }

    #[tokio::test]
    async fn no_limit_waits_to_completion() {
        // None — предел выключен: даже длинное будущее дожидается до конца.
        let r = with_tool_timeout(None, async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            "готово"
        })
        .await;
        assert_eq!(r, Ok("готово"));
    }
}

// ── Тесты приёмки issue #23 ────────────────────────────────────────────────

#[cfg(test)]
mod issue23_tests {
    use super::*;

    fn grep_params(pattern: Option<&str>, regex: Option<&str>) -> GrepCodeParams {
        GrepCodeParams {
            offset: None,
            repo: "r".into(),
            regex: regex.map(str::to_string),
            query: None,
            pattern: pattern.map(str::to_string),
            path_glob: None,
            glob: None,
            language: None,
            limit: None,
            context_lines: None,
        }
    }

    /// Пустая выдача по `pattern=` с метасимволами regex обязана называть
    /// настоящую причину: `pattern` — буквальная подстрока.
    #[test]
    fn pattern_with_regex_meta_gets_explicit_hint() {
        let hint = grep_pattern_meta_hint(&grep_params(Some("СтрНайти|Найти"), None))
            .expect("подсказка обязана быть");
        assert!(hint.contains("БУКВАЛЬНАЯ"), "{hint}");
        assert!(hint.contains("regex="), "{hint}");
    }

    #[test]
    fn plain_pattern_gets_no_meta_hint() {
        assert!(
            grep_pattern_meta_hint(&grep_params(Some("ПрофильПоНаименованию"), None)).is_none()
        );
    }

    /// Явный `regex=` — метасимволы законны, подсказки нет.
    #[test]
    fn regex_key_suppresses_meta_hint() {
        assert!(grep_pattern_meta_hint(&grep_params(Some("a|b"), Some("a|b"))).is_none());
    }

    /// `regex=""` равносилен незаданному ключу: поиск шёл по `pattern=`, и
    /// подсказка положена так же, как вызову без regex вовсе.
    #[test]
    fn empty_regex_does_not_suppress_meta_hint() {
        assert!(grep_pattern_meta_hint(&grep_params(Some("a|b"), Some(""))).is_some());
    }

    /// Удалённый узел: его пустую выдачу дополняем подсказкой (ключ `pattern`
    /// до него не доехал), а непустую — не трогаем.
    #[test]
    fn remote_empty_result_gets_hint() {
        let body = "{\"result\":{\"files\":{},\"shown\":0},\"_meta\":{}}".to_string();
        let out = inject_empty_grep_hint(body, Some("причина".into()));
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["hint"], "причина");
        assert_eq!(value["result"]["shown"], 0);
    }

    /// Подсказка удалённого узла (число oversize-файлов) не должна теряться:
    /// своя причина дописывается к ней, а не затирает её.
    #[test]
    fn remote_hint_is_extended_not_replaced() {
        let body = "{\"result\":{\"files\":{},\"shown\":0},\
                    \"hint\":\"Пропущено по размеру: 2.\"}"
            .to_string();
        let out = inject_empty_grep_hint(body, Some("поиск шёл по pattern=".into()));
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        let hint = value["hint"].as_str().unwrap();
        assert!(hint.contains("pattern="), "{hint}");
        assert!(hint.contains("Пропущено по размеру"), "{hint}");
    }

    #[test]
    fn remote_nonempty_result_keeps_body() {
        let body = "{\"result\":{\"files\":{\"a.rs\":[\"1: x\"]},\"shown\":1}}".to_string();
        let out = inject_empty_grep_hint(body.clone(), Some("причина".into()));
        assert_eq!(out, body);
    }

    /// `path` — синоним `path_glob`: ключ из встроенных инструментов чтения
    /// не должен молча терять отбор по файлу.
    #[test]
    fn name_params_treat_path_as_path_glob() {
        let p = NameParams {
            limit: None,
            offset: None,
            repo: "r".into(),
            name: "F".into(),
            language: None,
            path_glob: None,
            path: Some("Forms/Module.bsl".into()),
        }
        .normalize_path_alias();
        assert_eq!(p.path_glob.as_deref(), Some("Forms/Module.bsl"));
        assert!(
            p.path.is_none(),
            "синоним не должен уезжать на удалённый узел"
        );
    }

    /// После сведения `path` → `path_glob` ключ `path` не должен уезжать на
    /// удалённый узел даже как `null`: там он разбирается в «задан пустой путь».
    #[test]
    fn normalized_path_is_not_serialized() {
        let p = MultiNameParams {
            offset: None,
            repo: "r".into(),
            name: Some("F".into()),
            names: None,
            language: None,
            path_glob: None,
            path: Some("Forms/Module.bsl".into()),
        }
        .normalize_path_alias();
        let v = serde_json::to_value(&p).unwrap();
        assert!(v.get("path").is_none(), "path уехал на узел: {v}");
        assert_eq!(v["path_glob"], "Forms/Module.bsl");
    }

    /// Точка и фигурные скобки — метасимволы regex: значение `Module.bsl` или
    /// `a{2}` через `pattern=` ищется буквально, и при пустой выдаче об этом
    /// надо сказать (замечание приёмки к первой редакции подсказки).
    #[test]
    fn dot_and_braces_count_as_regex_metacharacters() {
        for value in ["Module.bsl", "a{2}", "ab+c"] {
            let hint = grep_pattern_meta_hint(&grep_params(Some(value), None))
                .unwrap_or_else(|| panic!("подсказка обязана быть для {value}"));
            assert!(hint.contains("БУКВАЛЬНАЯ"), "{value}: {hint}");
        }
    }

    #[test]
    fn path_glob_wins_over_path_alias() {
        let p = MultiNameParams {
            offset: None,
            repo: "r".into(),
            name: Some("F".into()),
            names: None,
            language: None,
            path_glob: Some("a/**".into()),
            path: Some("b/**".into()),
        }
        .normalize_path_alias();
        assert_eq!(p.path_glob.as_deref(), Some("a/**"));
    }
}

/// Issue #101, гонки кэша выдачи. Точки приостановки (`ServeCache::pause_point`)
/// и каналы задают порядок шагов без ожидания по времени.
#[cfg(test)]
mod issue101_race_tests {
    use super::*;
    use crate::serve_cache::{PauseHook, ServeCache};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    /// Обработчик: о каждой точке сообщает в `events`; в точке `point` один раз
    /// останавливается до сигнала из возвращённого канала.
    fn gate(point: &'static str, events: mpsc::Sender<String>) -> (PauseHook, mpsc::Sender<()>) {
        let (resume_tx, resume_rx) = mpsc::channel::<()>();
        let resume_rx = std::sync::Mutex::new(resume_rx);
        let fired = AtomicBool::new(false);
        let hook: PauseHook = Arc::new(move |reached: &str| {
            let _ = events.send(reached.to_string());
            if reached == point && !fired.swap(true, Ordering::SeqCst) {
                resume_rx.lock().unwrap().recv().unwrap();
            }
        });
        (hook, resume_tx)
    }

    fn local(language: &str) -> RepoEntry {
        RepoEntry {
            root_path: None,
            storage: None,
            ip: LEGACY_OWN_IP.to_string(),
            port: crate::federation::client::DEFAULT_REMOTE_PORT,
            is_local: true,
            language: Some(language.to_string()),
            processor: None,
            git_config: RepoGitConfig::default(),
        }
    }

    /// Первый запрос записал новую отметку и остановился перед сбросом. Второй
    /// с той же отметкой не должен прочитать старый ответ.
    #[test]
    fn same_new_mark_does_not_read_answer_before_reset() {
        let cache = Arc::new(ServeCache::new(3600, true));
        let key = ServeCache::key("bsl", "get_callers", &serde_json::json!({"name": "Run"}));
        let other = ServeCache::key("rust", "get_callers", &serde_json::json!({"name": "Run"}));
        cache.sync_index_mark("bsl", (1, 1));
        cache.sync_index_mark("rust", (2, 1));
        cache.insert(key.clone(), Arc::new("CallDirect".into()), "bsl", &[]);
        cache.insert(other.clone(), Arc::new("other".into()), "rust", &[]);
        assert!(!cache.sync_index_mark("bsl", (1, 1)), "прежняя отметка");
        assert!(cache.get(&key).is_some(), "прежняя отметка даёт попадание");

        let (events_tx, events) = mpsc::channel();
        let (hook, resume) = gate("index_mark_recorded", events_tx.clone());
        cache.set_pause_hook(Some(hook));
        let first = {
            let cache = cache.clone();
            std::thread::spawn(move || cache.sync_index_mark("bsl", (1, 2)))
        };
        assert_eq!(events.recv().unwrap(), "index_mark_recorded");

        let second = {
            let cache = cache.clone();
            let key = key.clone();
            std::thread::spawn(move || {
                let reset = cache.sync_index_mark("bsl", (1, 2));
                let answer = cache.get(&key).map(|p| p.to_string());
                events_tx.send(format!("answer:{answer:?}")).unwrap();
                reset
            })
        };
        // Второй либо ждёт замка (точка index_mark_wait), либо уже ответил.
        let mut answer = None;
        match events.recv().unwrap() {
            reached if reached == "index_mark_wait" => {}
            reached if reached.starts_with("answer:") => answer = Some(reached),
            reached => panic!("неожиданная точка {reached}"),
        }
        resume.send(()).unwrap();
        let answer = answer.unwrap_or_else(|| events.recv().unwrap());
        assert!(first.join().unwrap(), "первый сбросил кэш");
        assert!(!second.join().unwrap(), "второй не сбрасывал повторно");
        cache.set_pause_hook(None);
        assert_eq!(answer, "answer:None", "второй прочитал ответ до сброса");
        assert!(cache.get(&other).is_some(), "другой repo не затронут");
    }

    /// Первый запрос прошёл проверку поколения и остановился перед вставкой;
    /// второй сбросил кэш. Старый ответ не должен попасть в кэш ни в одной
    /// ветке вставки.
    #[test]
    fn answer_checked_before_reset_is_not_inserted_after_it() {
        let server = CodeIndexServer::with_repos(BTreeMap::from([
            ("bsl".to_string(), local("bsl")),
            ("rust".to_string(), local("rust")),
        ]));
        let answer = |deps: bool| -> Result<CallToolResult, ErrorData> {
            Ok(CallToolResult::structured(if deps {
                serde_json::json!({
                    "result": ["CallDirect"],
                    "_meta": {"dependent_files": ["CommonModules/Gamma/Ext/Module.bsl"]}
                })
            } else {
                serde_json::json!({"result": []})
            }))
        };
        // Граф BSL (полный срок без файлов), короткий срок без файлов, обычная с файлами.
        let cases = [
            ("bsl|get_callers|race", "bsl", true),
            ("rust|find_symbol|race", "rust", false),
            ("rust|get_callers|race", "rust", true),
        ];
        let mut leaked = Vec::new();
        for (key, repo, deps) in cases {
            let k = Some(key.to_string());
            server.maybe_cache(&k, repo, &answer(deps), server.cache.epoch(repo));
            assert!(
                server.cache.get(key).is_some(),
                "{key}: без сброса ответ кладётся"
            );
            server.cache.invalidate_scope(repo);

            let (events_tx, events) = mpsc::channel();
            let (hook, resume) = gate("before_cache_insert", events_tx);
            server.cache.set_pause_hook(Some(hook));
            let epoch = server.cache.epoch(repo);
            let worker = {
                let server = server.clone();
                let k = k.clone();
                let result = answer(deps);
                std::thread::spawn(move || server.maybe_cache(&k, repo, &result, epoch))
            };
            assert_eq!(events.recv().unwrap(), "before_cache_insert");
            server.cache.invalidate_scope(repo);
            assert_ne!(server.cache.epoch(repo), epoch, "сброс сменил поколение");
            resume.send(()).unwrap();
            worker.join().unwrap();
            server.cache.set_pause_hook(None);
            if server.cache.get(key).is_some() {
                leaked.push(key);
            }
        }
        assert!(leaked.is_empty(), "старый ответ вернулся в кэш: {leaked:?}");
    }

    /// Смена `data_version` из-за записи по другому файлу сбрасывает ответы repo,
    /// но не снимает пометку dirty с файла, который демон ещё не обработал.
    #[tokio::test]
    async fn data_version_reset_keeps_dirty_marks() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("index.db");
        let writer = crate::storage::Storage::open_file(&db).unwrap();
        let pool = crate::storage::StoragePool::open_file_readonly(
            &db,
            crate::storage::PoolConfig::default(),
        )
        .unwrap();
        let mut bsl = local("bsl");
        bsl.root_path = Some(tmp.path().to_path_buf());
        bsl.storage = Some(pool);
        let server = CodeIndexServer::with_repos(BTreeMap::from([
            ("bsl".to_string(), bsl),
            ("other".to_string(), local("bsl")),
        ]));
        let key = ServeCache::key("bsl", "find_symbol", &serde_json::json!({"name": "X"}));
        let other = ServeCache::key("other", "find_symbol", &serde_json::json!({"name": "X"}));

        server.sync_cache_with_index("bsl").await;
        server.cache.insert(
            key.clone(),
            Arc::new("old".into()),
            "bsl",
            &["Done.bsl".into()],
        );
        server
            .cache
            .insert(other.clone(), Arc::new("other".into()), "other", &[]);
        server
            .cache
            .mark_dirty("bsl", &[("Pending.bsl".to_string(), 200)]);
        server.sync_cache_with_index("bsl").await;
        assert!(
            server.cache.get(&key).is_some(),
            "прежняя отметка даёт попадание"
        );

        writer
            .set_data_version(crate::storage::Storage::INDEX_DATA_VERSION)
            .unwrap();
        server.sync_cache_with_index("bsl").await;
        assert!(
            server.cache.get(&key).is_none(),
            "смена data_version сбросила repo"
        );
        assert!(
            server.cache.is_path_stale("bsl", "Pending.bsl", 100),
            "пометка dirty для Pending.bsl сохранилась"
        );
        assert!(
            server.cache.get(&other).is_some(),
            "другой repo не затронут"
        );
    }
}
