# bsl-indexer / code-index v0.46.0

**Версия 0.42.0 — 2026-06-24**

---

## Что это

`code-index` — скомпилированный Rust-бинарник для структурного поиска по исходному коду. Он решает конкретную проблему: AI-модели (Claude Code, VS Code Copilot, собственные агенты) тратят десятки вызовов `grep`/`find` только чтобы найти одну функцию или проследить граф вызовов. На крупных репозиториях (60K+ файлов) это превращается в минуты ожидания.

`code-index` заменяет этот процесс на одиночный запрос к SQLite-индексу, результат которого возвращается за миллисекунды. Он парсит исходный код через tree-sitter в AST, записывает функции, классы, импорты, граф вызовов и полный текст в SQLite с FTS5. Фоновый демон поддерживает индекс в актуальном состоянии через file-watcher; MCP-сервер предоставляет 20 универсальных инструментов, а на 1С-репо добавляет ещё 17 BSL-специфичных — всего до 37.

**Для кого:** команды, работающие с крупными кодовыми базами; разработчики 1С, интегрирующие AI-агентов в рабочий процесс; любой, кто подключает Claude Code к проекту с тысячами файлов.

**Два бинарника:**
- `code-index` — публичный, поддерживает Python, Rust, Go, Java, JavaScript, TypeScript, PHP, C, C++, C#, Ruby, Swift, HTML + текстовые файлы.
- `bsl-indexer` — приватный, включает всё из `code-index` плюс 17 BSL-специфичных MCP-инструментов для конфигураций 1С:Предприятие.

---

## Архитектура

### Два процесса

| Процесс | Роль | Запуск |
|---|---|---|
| **Daemon** (единственный писатель) | Обходит папки, парсит файлы, пишет в SQLite | `code-index daemon run` / Scheduled Task / systemd |
| **MCP serve** (только чтение) | Принимает запросы от AI-клиентов, читает SQLite | `code-index serve --transport http --port 8011` |

Демон держит глобальный PID-lock (`daemon.pid`) — на машине работает ровно один экземпляр. MCP-сервер открывает SQLite в `SQLITE_OPEN_READ_ONLY`; сколько угодно параллельных Claude Code / VS Code / субагентов могут работать с одним репо без блокировок.

Перед каждым tool-call MCP опрашивает у демона статус папки. Если индексация ещё идёт — инструмент возвращает структурированный JSON с прогрессом, а не сваливается с ошибкой.

### Схема SQLite (`.code-index/index.db`)

База данных создаётся автоматически в каждом индексируемом репозитории.

| Таблица | Назначение |
|---|---|
| `files` | Метаданные файлов: path, content_hash, language, mtime, file_size, lines_total |
| `functions` | AST-функции и процедуры: name, qualified_name, args, body, line_start/end, override_type/target |
| `classes` | AST-классы и HTML-элементы: name, bases, docstring, body |
| `imports` | Импорты и зависимости: module, name, alias, kind |
| `calls` | Граф вызовов: caller → callee, line |
| `variables` | Переменные и HTML-атрибуты (CSS-классы, input-поля) |
| `text_files` | Содержимое текстовых файлов (.md, .yaml, .json, .xml и др.) для FTS |
| `file_contents` | **v0.8.0**: содержимое code-файлов (.py, .bsl, .rs, .ts и др.) в формате zstd |
| `fts_functions` | FTS5 — полнотекстовый поиск по функциям |
| `fts_classes` | FTS5 — полнотекстовый поиск по классам |
| `fts_text_files` | FTS5 — полнотекстовый поиск по текстовым файлам |
| `text_contents` | Сжатое (zstd) хранение содержимого текстовых файлов (migrate_v5) |

**Дополнительные таблицы для BSL-репо** (создаются только при `language = "bsl"`, наполняются из XML-выгрузки конфигурации):

| Таблица | Назначение |
|---|---|
| `metadata_objects` | Объекты метаданных: тип, имя, синоним, реквизиты (JSON), роли |
| `metadata_modules` | Модули объектов: object/manager module, общие модули |
| `metadata_forms` | Управляемые формы и их обработчики событий |
| `event_subscriptions` | Подписки на события из `EventSubscriptions/*.xml` |
| `proc_call_graph` | Граф вызовов процедур BSL (caller→callee, `call_type`) |
| `data_links` | Граф связей данных: рёбра объект→объект по ссылочным типам (attr / tabular_attr / register_dim / addressing_attr / recorder / owner / metadata_property / subsystem_content / …) |
| `role_rights` | Права ролей на объекты из `Roles/<X>/Ext/Rights.xml` |
| `metadata_code_usages` | Обратный индекс обращений к объектам метаданных в коде `.bsl` |
| `procedure_enrichment` | Смысловые термы процедур (механические + опц. LLM-обогащение) |

Миграции схемы идемпотентны и накатываются автоматически при первом запуске новой версии: v2 (override_type/target для BSL), v3 (mtime/file_size), v4 (`file_contents` — zstd-контент code-файлов), v5 (`text_contents` — zstd-контент текстовых файлов).

### Поддерживаемые языки

| Язык | Парсер | Расширения |
|---|---|---|
| Python | tree-sitter-python | `.py` |
| JavaScript | tree-sitter-javascript | `.js`, `.jsx` |
| TypeScript | tree-sitter-typescript | `.ts`, `.tsx` |
| Java | tree-sitter-java | `.java` |
| Rust | tree-sitter-rust | `.rs` |
| Go | tree-sitter-go | `.go` |
| 1C (BSL) | tree-sitter-onescript | `.bsl`, `.os` |
| HTML | tree-sitter-html | `.html`, `.htm` |
| XML (1C) | quick-xml | `.xml` (метаданные конфигурации) |

Текстовые файлы `.md`, `.json`, `.yaml`, `.toml`, `.sql`, `.env` и другие индексируются для FTS и доступны через `read_file`/`grep_text`.

XML-файл выгрузки 1С попадает в кодовый индекс, если распознан объект
метаданных (с 0.51.0 — все 45 типов верхнего уровня, включая роли,
определяемые типы, HTTP-сервисы и общие формы). По таким файлам работают
`grep_code`, `find_symbol`, `get_class`; `grep_text` их не видит. Прочий XML —
в том числе `Configuration.xml`, где объекта метаданных нет, — остаётся
текстовым, и ищется как раньше через `grep_text`/`search_text`.

### Federation (serve.toml)

Один MCP-сервер может обслуживать репозитории с нескольких машин. Если в `CODE_INDEX_HOME` есть `serve.toml` — сервер при получении tool-call с `repo=X` проверяет IP репо: если совпадает с `[me].ip` — читает локальный SQLite, иначе форвардит POST-запрос к удалённому `serve`. Всё это прозрачно для клиента, который видит одинаковый URL и одинаковый параметр `repo`.

---

## Установка

### Готовые бинарники (GitHub Releases)

На каждый тег публикуются 6 архивов, в каждом один исполняемый файл:

```
code-index-windows-x64.zip   / code-index-linux-x64.tar.gz  / code-index-macos-arm64.tar.gz
bsl-indexer-windows-x64.zip  / bsl-indexer-linux-x64.tar.gz / bsl-indexer-macos-arm64.tar.gz
```

Скачать: https://github.com/Regsorm/code-index-mcp/releases

Пошаговая установка вручную на Windows — [manual-install.md](manual-install.md).

### Сборка из исходников

```bash
git clone https://github.com/Regsorm/code-index-mcp.git
cd code-index-mcp

# Публичный бинарник
cargo build --release -p code-index

# bsl-indexer с 1С-инструментами и опциональным LLM-обогащением
cargo build --release -p bsl-indexer --features enrichment
```

Требования: Rust 1.78+. Подробности сборки под Linux: [docs/deploy-vm-rag.md](deploy-vm-rag.md).

### Минимальная настройка

1. Создайте папку, положите туда бинарник:
   ```
   C:\tools\code-index\code-index.exe
   ```

2. Укажите переменную окружения:
   ```powershell
   # Windows
   setx CODE_INDEX_HOME "C:\tools\code-index"
   ```
   ```bash
   # Linux / macOS
   export CODE_INDEX_HOME="$HOME/.local/code-index"
   ```

3. Создайте `$CODE_INDEX_HOME/daemon.toml` с путями к репозиториям:
   ```toml
   [daemon]
   http_port = 0   # 0 = выбрать свободный порт автоматически

   [[paths]]
   path = "C:/your-repo"
   ```

4. Запустите демон и MCP-сервер:
   ```bash
   code-index daemon run          # в отдельном окне или как фоновый процесс
   code-index serve --transport http --port 8011 --config "C:\tools\code-index\daemon.toml"
   ```
   Без `--config` (и без `--path`) сервер обслуживает только текущую папку под алиасом `default`, а не папки из `daemon.toml`. HTTP-сервер встроен в бинарник, отдельный веб-сервер не нужен.

5. Добавьте в `.mcp.json` проекта:
   ```json
   {
     "mcpServers": {
       "code-index": {
         "type": "http",
         "url": "http://127.0.0.1:8011/mcp"
       }
     }
   }
   ```

**Автозапуск на Windows** через Scheduled Task:
```powershell
powershell -ExecutionPolicy Bypass -File scripts\install-daemon-autostart.ps1 `
  -BinaryPath "C:\tools\code-index\code-index.exe" `
  -CodeIndexHome "C:\tools\code-index" `
  -StartNow
```

---

## Конфигурация

### daemon.toml — полный референс

Файл живёт в `$CODE_INDEX_HOME/daemon.toml`. Содержит три секции.

#### Секция `[daemon]`

| Параметр | Тип | По умолчанию | Описание |
|---|---|---|---|
| `http_host` | string | `"127.0.0.1"` | Хост HTTP health-эндпоинта демона |
| `http_port` | u16 | `0` | Порт; `0` = выбрать свободный автоматически |
| `log_level` | string | `"info"` | Уровень логирования (перекрывается `RUST_LOG`) |
| `max_concurrent_initial` | usize | `1` | Сколько папок одновременно проходят initial reindex |

#### Секция `[indexer]` (v0.8.0)

| Параметр | Тип | По умолчанию | Описание |
|---|---|---|---|
| `max_code_file_size_bytes` | usize | `16777216` (16 МБ) | Глобальный лимит размера code-файла для сохранения content в `file_contents` |

#### Секция `[cap]` (v0.38.0) — страж размера ответа

Защищает от disk-offload на стороне клиента: тяжёлые ответы усекаются в источнике (массивы — до сэмпла с маркером `_total`/`_truncated`, длинные тела функций — до навигационного стаба с диапазоном строк).

| Параметр | Тип | По умолчанию | Описание |
|---|---|---|---|
| `cap_enabled` | bool | `true` | Глобальный выключатель стража |
| `max_response_bytes` | usize | `48000` | Бюджет размера JSON-ответа; сверх него усекается самый тяжёлый массив |
| `cap_tools` | array | `bsl_sql`, `find_references`, `get_register_writers` | Инструменты под капом массивов (инструменты со своей постраничной выдачей сюда не входят) |
| `max_function_body_chars` | usize | `15000` | Порог тела функции для навигационного стаба (`get_function`/`get_class`) |

#### Секция `[[cache_targets]]` (v0.42.0) — канал инвалидации кэша

С v0.42.0 у `serve` есть встроенный кэш результатов с по-файловой свежестью. Демон шлёт `serve` событийную инвалидацию (`/mark-dirty`, `/invalidate`) при изменении файлов. Без этой секции (и у `serve` по stdio) `serve` замечает фиксации демона по `PRAGMA data_version` базы и сбрасывает кэш репозитория целиком. Одна строка на каждый `serve`-инстанс:

```toml
[[cache_targets]]
url = "http://127.0.0.1:8013"
```

#### Секция `[[paths]]`

| Параметр | Тип | По умолчанию | Описание |
|---|---|---|---|
| `path` | string | — | Абсолютный путь к репозиторию (обязательно) |
| `alias` | string | последний сегмент пути | Имя репо для параметра `repo` в tool-call |
| `language` | string | auto-detect | Язык: `python`, `rust`, `go`, `java`, `javascript`, `typescript`, `bsl` |
| `debounce_ms` | u64 | 1500 | Задержка watcher (мс) перед переиндексацией после изменения |
| `batch_ms` | u64 | 2000 | Верхняя граница накопления событий в одном батче |
| `max_code_file_size_bytes` | usize | из `[indexer]` / 16 МБ | Per-path лимит для `file_contents` (приоритет над глобальным) |

**Пример:**
```toml
[daemon]
http_port = 0
max_concurrent_initial = 1

[indexer]
max_code_file_size_bytes = 5242880

[[paths]]
path = "C:/your-main-repo"
alias = "main"
language = "python"

[[paths]]
path = "C:/your-bsl-repo"
alias = "ut"
language = "bsl"
debounce_ms = 500
max_code_file_size_bytes = 10485760
```

**Приоритет `max_code_file_size_bytes`:** per-path → `[indexer]` → дефолт 5 МБ.

#### Секция `[enrichment]` (только bsl-indexer)

Опциональная; при отсутствии — LLM-обогащение выключено.

| Параметр | По умолчанию | Описание |
|---|---|---|
| `enabled` | `false` | Главный тумблер |
| `provider` | `"openai_compatible"` | Протокол (POST /v1/chat/completions) |
| `url` | — | URL endpoint'а (OpenRouter, Ollama, любой совместимый) |
| `model` | — | Имя модели в нотации провайдера |
| `api_key_env` | `null` | Имя env-переменной с API-ключом |
| `batch_size` | `20` | Количество параллельных HTTP-соединений |
| `prompt_template` | встроенный | Шаблон system-промпта для генерации терминов |

### serve.toml — federation

Живёт в `$CODE_INDEX_HOME/serve.toml`. При его наличии сервер активирует федеративный режим.

```toml
[me]
ip = "192.0.2.10"      # IP этой машины
# token = "..."        # заготовка под авторизацию (rc7)

[[paths]]
alias = "ut"
ip = "192.0.2.50"      # репо находится на другой машине
# port = 8011          # optional, default 8011

[[paths]]
alias = "dev"
ip = "192.0.2.10"      # репо на этой же машине
```

Правило форвардинга: `repo.ip == me.ip` → локальный SQLite, иначе `POST /federate/<tool>` к удалённому serve. IP-whitelist: допускаются только адреса из `[[paths]]` плюс loopback.

**Важно:** при добавлении нового инструмента в протокол (например `grep_code` в v0.8.0) обе ноды федерации должны быть обновлены синхронно, иначе старая нода вернёт 404 на новый route.

### .code-index/config.json — per-project

Создаётся автоматически при первом запуске. Переопределяет дефолты для конкретного репозитория.

| Параметр | По умолчанию | Описание |
|---|---|---|
| `exclude_dirs` | `[]` | Дополнительные каталоги для исключения |
| `exclude_file_patterns` | `[]` | Glob-паттерны имён файлов (по basename) |
| `extra_text_extensions` | `[]` | Дополнительные расширения для FTS |
| `max_file_size` | `1048576` (1 МБ) | Лимит текстового файла |
| `max_code_file_size_bytes` | `5242880` (5 МБ) | Лимит content code-файла (Phase 2) |
| `max_files` | `0` (без лимита) | Максимальное число файлов |
| `bulk_threshold` | `10` | Порог для bulk-режима (drop indexes → insert → rebuild) |
| `languages` | все поддерживаемые | Активные языки AST-парсинга |
| `batch_size` | `2000` | Записей в одной транзакции |
| `storage_mode` | `"auto"` | Режим SQLite: `auto` / `memory` / `disk` |
| `memory_max_percent` | `50` | Какую долю СВОБОДНОЙ памяти разрешено занять под базу в auto-режиме |
| `memory_estimate_factor` | `2.0` | Во сколько раз работа в памяти дороже веса исходников (auto-режим) |
| `chunk_budget_bytes` | `536870912` (512 МБ) | Сколько байт исходников идёт в один заход полного разбора; `0` — без деления |
| `debounce_ms` | `1500` | Задержка watcher (мс) |
| `batch_ms` | `30000` | Максимальное время накопления батча (мс) |
| `bulk_batch_threshold` | `8000` | С какого числа изменившихся файлов пачку выгоднее обработать полным проходом |
| `flush_interval_sec` | `30` | Интервал периодической записи на диск |

---

## MCP-инструменты — все 37

Каждый tool-call принимает обязательный параметр `repo: String` — алиас репозитория из `daemon.toml`. Исключение: `get_stats` (без `repo` возвращает сводку по всем репо).

### Универсальные инструменты (20 штук)

#### Поиск по AST

| Инструмент | Описание |
|---|---|
| `search_function` | Полнотекстовый поиск по функциям (имя, docstring, тело) |
| `search_class` | Полнотекстовый поиск по классам |
| `get_function` | Получить функцию по точному имени |
| `get_class` | Получить класс по точному имени |
| `find_symbol` | Поиск по всем таблицам (функции, классы, переменные, импорты) |
| `get_callers` | Кто вызывает данную функцию (граф вызовов). Для конфигураций 1С — плюс привязки обработчиков форм: их выполняет платформа, вызова в коде нет; и вызовы с квалификатором: `ОбщийМодуль.Метод`, `Справочники.Объект.Метод`, вызов метода объекта из модуля его формы |
| `get_callees` | Что вызывает данная функция (граф вызовов). Для 1С у вызова с приёмником место определения берётся из привязки графа |
| `get_imports` | Импорты файла или модуля |
| `get_file_summary` | Полная карта файла: функции, классы, импорты, переменные |
| `find_path` | **(v0.23.0)** Кратчайший путь в графе вызовов между двумя функциями (BFS по `calls`, любой язык, `max_depth=5`). Для 1С путь продолжается через вызов с приёмником по привязке графа |
| `get_call_tree` | **(v0.23.0)** Дерево вызовов от функции вниз/вверх (`direction=callees\|callers`, `max_depth`, `max_nodes`). Для 1С вверх — с вызовами с квалификатором, вниз — по привязке графа. С v1.2.2 ответ ограничен по размеру (48 КБ по умолчанию): сокращённый — без `tree`, с `edges_total`/`edges_shown` и подсказкой, как добрать остальное |
| `search_text` | Полнотекстовый (FTS5) поиск по текстовым файлам |

**Пример — `get_function`:**
```json
// Запрос:
{ "repo": "main", "function_name": "process_order" }

// Ответ:
{
  "name": "process_order",
  "file_path": "src/orders/processor.py",
  "line_start": 142,
  "line_end": 201,
  "language": "python",
  "body": "..."
}
```

**Пример — `get_callers`:**
```json
// Запрос:
{ "repo": "main", "function_name": "send_notification" }

// Ответ:
[
  { "caller_name": "process_order", "caller_file": "src/orders/processor.py", "line": 195 },
  { "caller_name": "cancel_order",  "caller_file": "src/orders/cancel.py",    "line": 47 }
]
```

**Пример — `search_function`:**
```json
// Запрос:
{ "repo": "main", "query": "authentication", "language": "python", "path_glob": "src/auth/**" }

// Ответ:
[
  { "name": "authenticate_user", "file_path": "src/auth/backend.py", "line_start": 23, "line_end": 61 },
  { "name": "check_auth_token",  "file_path": "src/auth/middleware.py", "line_start": 88, "line_end": 110 }
  // ...
]
```

#### Regex-поиск

| Инструмент | Описание |
|---|---|
| `grep_body` | Regex/подстрока по телам функций и классов (поддерживает точки и спецсимволы) |
| `grep_text` | Regex по содержимому текстовых файлов (.yaml, .md, .toml и др.; XML объектов 1С сюда НЕ входит — он кодовый) |
| `grep_code` | **(v0.8.0)** Regex по содержимому code-файлов через таблицу `file_contents` — включая XML объектов 1С |

Все три принимают: `regex?: string`, `path_glob?: string`, `language?: string`, `limit?: int`, `context_lines?: int`.

**Пример — `grep_body`:**
```json
// Запрос:
{ "repo": "ut", "pattern": "Справочники.Контрагенты", "language": "bsl" }

// Ответ:
[
  {
    "file_path": "src/Catalogs/Products/ObjectModule.bsl",
    "name": "OnWrite",
    "kind": "function",
    "line_start": 45,
    "line_end": 82,
    "match_lines": [51, 63, 78],
    "match_count": 3
  }
]
```

**Пример — `grep_code` (v0.8.0):**
```json
// Запрос:
{ "repo": "main", "regex": "def\\s+\\w+Payment", "language": "python", "context_lines": 2 }

// Ответ:
[
  {
    "path": "src/billing/stripe.py",
    "line": 89,
    "content": "def processPayment(amount, currency):",
    "context_before": ["# Stripe integration", "class StripeGateway:"],
    "context_after": ["    \"\"\"Process a payment via Stripe.\"\"\"", "    client = stripe.Client()"]
  }
]
```

#### Файловые операции (Phase 1, v0.7.0+)

| Инструмент | Описание |
|---|---|
| `list_files` | Список файлов репо с фильтрами `pattern` (glob), `path_prefix`, `language`, `limit` |
| `stat_file` | Метаданные файла: exists, size, mtime, language, lines_total, category, oversize (v0.8.0) |
| `read_file` | Содержимое файла с диапазоном строк `line_start`/`line_end` (1-based). Soft-cap: 5000 строк или 500 КБ; hard-cap: 2 МБ |

**Пример — `stat_file`:**
```json
// Запрос:
{ "repo": "main", "path": "src/orders/processor.py" }

// Ответ:
{
  "exists": true,
  "path": "src/orders/processor.py",
  "language": "python",
  "size": 8240,
  "mtime": 1746393600,
  "lines_total": 201,
  "content_hash": "a3f7c...",
  "indexed_at": "2026-05-05T10:00:00Z",
  "category": "code",
  "oversize": false
}
```

**Пример — `read_file` (v0.8.0, code-файл):**
```json
// Запрос:
{ "repo": "main", "path": "src/orders/processor.py", "line_start": 140, "line_end": 160 }

// Ответ:
{
  "content": "def process_order(order_id):\n    ...",
  "lines_returned": 21,
  "lines_total": 201,
  "truncated": false,
  "category": "code"
}
```

**Ответ для oversize-файла:**
```json
{
  "category": "code",
  "content": "",
  "oversize": true,
  "file_size": 8650240,
  "size_limit": null,
  "hint": "Файл oversize: content не сохранён в индексе. Используйте get_function/get_class/grep_body."
}
```

#### Статистика и здоровье

| Инструмент | Описание |
|---|---|
| `get_stats` | Статистика индекса: файлы, функции, классы, языки, статус. `repo` опционален — без него возвращает fan-out по всем репо |
| `health` | Статус MCP-сервера и список подключённых репо |

**Пример — `get_stats`:**
```json
// Запрос: {}  (без repo)

// Ответ:
[
  { "repo": "main",   "files": 4821,  "functions": 28350, "classes": 1240, "status": "ready" },
  { "repo": "ut",     "files": 32599, "functions": 282575, "classes": 14200, "status": "ready" },
  { "repo": "remote", "status": "unreachable", "error": "timeout 5s" }
]
```

### BSL-специфичные инструменты (18 штук)

Активируются автоматически при наличии хотя бы одного `[[paths]]` с `language = "bsl"` в `daemon.toml`. Доступны только в сборке `bsl-indexer`. Появляются в `tools/list` условно (conditional registration); при смене состава BSL-репо сервер шлёт `notifications/tools/list_changed`.

| Инструмент | Описание |
|---|---|
| `query_call_sites` | **Вызовы с контекстом места:** где именно вызывается процедура — в цикле (`in_loop`), в `Попытке` (`in_exception`), на какой глубине вложенности (`depth`). Широкий запрос не разбирается: сужение обязательно (`callee`/`caller`/`path`), за вызов разбирается не более 50 модулей (`files_scanned`, `files_limit`, `candidates_truncated`), выдача ограничена `limit` |
| `get_node_structure` | **Скелет процедуры:** циклы, `Попытка` и ветки с номерами строк и глубиной вложенности — без чтения тела целиком. `max_depth` (по умолчанию 3) ограничивает глубину (`depth_truncated` при обрезке), `limit` — потолок числа блоков |
| `get_line_context` | **Что находится на строке:** процедура, все содержащие строку блоки (цикл, `Попытка`, ветка) с номерами строк и глубиной, признаки `in_loop`/`in_exception`/`depth` |
| `get_object_structure` | Полная структура объекта конфигурации 1С по `full_name` без запуска платформы: реквизиты с типами и синонимами, табличные части, измерения/ресурсы регистров, значения перечислений, предопределённые, свойства проведения, владельцы. `sections` — узкая выборка; `name_like`+`meta_type` (v0.41.0) — структуры всех объектов темы за один вызов |
| `get_object_profile` | **(v0.21.0)** «Паспорт» объекта за один вызов: структура + формы + модули + связи данных вместо серии вызовов. `sections` сужает ответ |
| `get_form_handlers` | Обработчики событий управляемой формы по `(owner_full_name, form_name)` |
| `get_event_subscriptions` | Все подписки на события из `EventSubscriptions/*.xml`; фильтры по handler-модулю, событию, объекту-источнику |
| `get_data_links` | **(v0.10.0)** Граф связей данных: на что ссылается объект / кто ссылается на него (`direction=out\|in\|both`, `depth=1..4`) |
| `find_data_path` | **(v0.10.0)** Цепочка ссылочных связей от одного объекта к другому (BFS по `data_links`) |
| `get_register_writers` | **(v0.16.0)** Регистраторы регистра / движения документа: для регистра — пишущие документы, для документа — регистры-приёмники |
| `posting_map` | **(v1.9.0)** Карта механизма проведения документа: декларативные движения (`declared`), код, достижимый от обработчика проведения по графу вызовов, фактические записи движений `Движения.<Регистр>.Добавить`/`.Записать` (`writes`) и упоминания регистров (`mentions`); `registers_without_code` — регистры, отсутствующие в коде |
| `find_references` | **(v0.21.0)** «Карта влияния» объекта одним вызовом: реверс `data_links` + обращения в коде `.bsl` + права ролей |
| `get_dcs_schema` | **(v1.4.0)** Схема компоновки данных за один вызов: наборы с полями и текстами запросов, связи, параметры, варианты. Оба формата выгрузки: Конфигуратор и 1C:EDT |
| `find_path_bsl` | **(v0.23.0, ранее `find_path`)** Цепочка вызовов между двумя процедурами (recursive CTE по `proc_call_graph` с `call_type`) |
| `search_terms` | **(v0.30.0)** Смысловой поиск процедур по механически обогащённым термам (имя процедуры, имя/синоним объекта, комментарий); LLM не нужен. LLM-обогащение (`bsl-indexer enrich`) — опциональная надстройка |
| `get_role_rights` | **(v1.0.0)** Права ролей одним вызовом: по объекту — роли со списком прав каждой, по роли — объекты с правами. Источник — таблица `role_rights` |
| `bsl_sql` | **(v0.21.0)** Произвольный read-only `SELECT`/`WITH` по `index.db` репо — длинный хвост вопросов по метаданным/графам (роли/RLS, join'ы, агрегации) без отдельного named-tool |

**Пример — `get_object_structure`:**
```json
// Запрос:
{ "repo": "ut", "full_name": "Document.SalesOrder" }

// Ответ:
{
  "name": "SalesOrder",
  "meta_type": "Document",
  "attributes": [
    { "name": "Counterparty", "type": "CatalogRef.Counterparties" },
    { "name": "Amount",       "type": "Number" }
  ],
  "tabular_sections": [
    { "name": "Goods", "columns": ["Nomenclature", "Quantity", "Price"] }
  ]
}
```

**Пример — `find_path_bsl`:**
```json
// Запрос:
{ "repo": "ut", "from": "ОбработкаПроведения", "to": "ДвиженияПоРегиструНакопления" }

// Ответ — рёбра пути:
[
  { "caller": "ОбработкаПроведения", "callee": "РассчитатьИтоги" },
  { "caller": "РассчитатьИтоги",     "callee": "ДвиженияПоРегиструНакопления" }
]
```

**Все поисковые инструменты** (`search_function`, `search_class`, `get_function`, `get_class`, `find_symbol`, `search_text`, `grep_body`) поддерживают параметр `path_glob` для ограничения выдачи по подкаталогу. Пример: `path_glob="Documents/**/*.bsl"`.

---

## Хранение содержимого файлов (Phase 2)

### Таблица `file_contents` и полное чтение code-файлов

До v0.8.0 `read_file` для `.py`/`.bsl`/`.rs`/`.ts` возвращал `category="code"` с пустым `content`. Начиная с v0.8.0 содержимое code-файлов хранится в новой таблице `file_contents` (миграция v4) в формате zstd-сжатия.

Backfill выполняется автоматически при первом запуске v0.8.0 на существующей базе. Реализован через отдельную фазу `list_code_files_without_content()` — обходит все code-файлы без записи в `file_contents` независимо от того, менялся ли их mtime. Это отличает backfill от инкрементального watcher, который срабатывает только при изменениях. Backfill идемпотентен (`INSERT OR REPLACE`).

Ориентиры по времени на крупном BSL-репо (~15 665 файлов, ~620 МБ исходников): однократный backfill ~30–40 секунд, итоговый размер blob — ~120 МБ (сжатие ~5×).

### Инструмент grep_code

`grep_code` — новый инструмент для regex-поиска по содержимому code-файлов. Закрывает слепую зону `grep_body`, который ищет только внутри тел функций и классов. `grep_code` покрывает весь файл: комментарии, директивы компилятора, строки вне функций, объявления переменных на уровне модуля.

Файлы с `oversize=1` пропускаются при `grep_code` — для них по-прежнему доступны `get_function`/`get_class`/`grep_body` по AST-данным.

### Oversize-механика

Файлы крупнее `max_code_file_size_bytes` (дефолт 5 МБ) индексируются полностью по AST, FTS и графу вызовов, но их content не сохраняется в `file_contents`. Вместо этого запись получает `oversize=1, content_blob=NULL`. При `read_file` и `grep_code` для таких файлов возвращается сигнальный ответ с подсказкой.

### Защита от zstd-bomb

Все операции декомпрессии идут через helper `decode_zstd_safe` с лимитом 256 МБ на разжатый размер. Превышение возвращает ошибку без дополнительной аллокации памяти. Лимит выбран с многократным запасом над дефолтным `max_code_file_size_bytes` × коэффициент zstd (~5×).

---

## Эволюция v0.8.0 → v0.42.0 (ключевые вехи)

| Версия | Что добавилось |
|---|---|
| v0.10.0 | Граф связей данных 1С (`get_data_links` / `find_data_path`) — рёбра объект→объект по ссылочным типам |
| v0.16.0 | `get_register_writers` — регистраторы регистра / движения документа |
| v0.21.0 | «Карта влияния» и произвольный SQL: `find_references`, `bsl_sql`, `get_object_profile` + таблицы `role_rights` и `metadata_code_usages`; счётчик BSL-tools 8 → 11 |
| v0.23.0 | Универсальный граф вызовов: `find_path` (кратчайший путь) и `get_call_tree` (дерево); BSL-`find_path` переименован в `find_path_bsl` |
| v0.30.0 | `search_terms` — механическое обогащение термов при индексации (без LLM), триграммный FTS |
| v0.32.0 | Синонимы всех объектов, секции `posting`/`owners`/`value_types`/`commands` в структуре, brace-альтернативы `{a,b}` в `path_glob` |
| v0.38.0 | Страж выдачи `[cap]` — защита от disk-offload (усечение тяжёлых массивов и тел до сэмпла/стаба) |
| v0.40.0 | Срез внутренних техполей (id / хэши / таймстемпы) из ответов модели |
| v0.41.0 | Критерий-селектор `name_like`+`meta_type` у `get_object_structure` — структуры всех объектов темы за один вызов |
| v0.42.0 | Встроенный в `serve` кэш результатов с по-файловой свежестью и событийной инвалидацией; срез `_meta`; отдельный прокси `mcp-cache-ci` для ci-цепочки больше не нужен |

Полный список изменений — [CHANGELOG.md](../CHANGELOG.md).

---

## Производительность и ограничения

### Бенчмарки (HDD, Windows, август 2026)

| Кодовая база | Файлов | Полная индексация | Запуск на готовом индексе |
|---|---|---|---|
| Управление Торговлей | 57 072 | 2 мин 41 с | 2,3 с |
| Бухгалтерия предприятия | 88 284 | 5 мин 51 с | 5,3 с |
| сайт на PHP | 157 772 | 13 мин 1 с | 8,0 с |

Полная индексация — разбор с нуля; у Бухгалтерии это 2 мин 38 с ядро, 1 мин 58 с надстройка 1С, 56 с сброс базы на диск. Повторный запуск использует `mtime + file_size` fast-path: только `stat()` на каждый файл, без чтения и без SHA-256.

### Время поиска

| Операция | Время |
|---|---|
| Поиск функции по имени | около 10 мс по HTTP, повторный из кэша — доли миллисекунды |
| Граф вызовов (get_callers/get_callees) | миллисекунды |
| FTS-поиск по 261K функций | около 10 мс по HTTP |
| read_file (code, zstd-decode) | < 10 мс |

### Ограничения `read_file`

- **Soft-cap:** 5000 строк или 500 КБ (возвращается `truncated=true`).
- **Hard-cap:** 2 МБ — запрос отклоняется.

### Ограничения `grep_text` / `grep_code`

- Hard-cap на суммарный размер ответа: 1 МБ.

### Что не индексируется

- **Бинарные форматы 1С** (`.epf`, `.erf`, `.cf`, `.cfe`) — требуют предварительной распаковки внешним инструментом.
- **Файлы без расширения** (`Dockerfile`, `Makefile`, `Jenkinsfile`, `.gitignore`) — слепая зона walker.
- **Git-история** — индексируется только текущий срез файловой системы.
- **Oversize code-файлы** — content не сохраняется, доступны только AST-операции.

### Совместимость federation

Обе ноды federation должны быть одной версии. При добавлении нового инструмента (как `grep_code` в v0.8.0) обновление нод должно быть синхронным: старая нода вернёт `404` на новый `/federate/grep_code`.

---

## Совместимость и поддержка

### MCP-протокол

Реализован через библиотеку `rmcp 1.3`. Транспорты:
- `streamable-http` (рекомендуемый): `http://host:port/mcp`.
- `stdio`: для совместимости с клиентами, поддерживающими только stdio.

В обоих транспортах демон индексации должен быть запущен: без него инструменты отвечают `daemon_offline`.

### MCP API — обратная совместимость

Все новые поля в ответах — `Option<...>` или `default false`. Старые клиенты, не знающие о новых полях, продолжают работать без изменений. Добавление `read_file` для code-файлов в v0.8.0 — улучшение, не breaking change (раньше возвращался пустой content, теперь реальный).

### Storage API

`code-index-core` предоставляет библиотеку для прямой работы с SQLite. Связанные параметры сгруппированы в именованные структуры `CodeWriteParams`, `TextWriteParams`, `ReadFileOptions` и `GrepBodyOptions`; `worker::run_worker` остаётся внутренним API крейта. Внешних публичных callers сейчас нет, но при прямом использовании крейта нужно передавать соответствующую структуру параметров.

### Схема БД

Миграция v4 идемпотентна. Откат на v0.7.x просто игнорирует новую таблицу `file_contents` — чтение старых данных совместимо в обе стороны.

### Платформы

| Платформа | Статус |
|---|---|
| Windows x64 (gnu) | Поддерживается, CI-артефакт |
| Linux x64 (gnu / musl) | Поддерживается, CI-артефакт |
| macOS arm64 | Поддерживается, CI-артефакт |

### Сборка из исходников

Требуется Rust 1.78+. Установить: https://rustup.rs

### Лицензия

MIT. Файл [LICENSE](../LICENSE).

---

## Куда обращаться

- **GitHub:** https://github.com/Regsorm/code-index-mcp
- **Релизы и готовые бинарники:** https://github.com/Regsorm/code-index-mcp/releases
- **Документация по bsl-indexer:** [docs/bsl-indexer.md](bsl-indexer.md)
- **Деплой на Linux:** [docs/deploy-vm-rag.md](deploy-vm-rag.md)
- **Архитектура workspace:** [docs/bsl-indexer-architecture.md](bsl-indexer-architecture.md)
