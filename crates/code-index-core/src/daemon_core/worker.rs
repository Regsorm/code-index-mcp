// Worker одной отслеживаемой папки. Делает initial reindex + держит watcher-цикл.
//
// Работа полностью блокирующая (tree-sitter, rayon, notify), поэтому worker
// запускается из runner'а через `tokio::task::spawn_blocking`. Взаимодействие с
// tokio-миром только через `DaemonState` (асинхронный RwLock) и через
// `shutdown_rx` (broadcast).

use anyhow::Context as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::extension::{LanguageProcessor, ProcessorRegistry};
use crate::indexer::config::IndexConfig;
use crate::indexer::file_types::{categorize_file_in_repo, FileCategory};
use crate::indexer::hasher;
use crate::indexer::{CodeWriteParams, ContentInput, Indexer, TextWriteParams};
use crate::parser::text::TextParser;
use crate::parser::LanguageParser;
use crate::parser::ParserRegistry;
use crate::storage::memory::StorageConfig;
use crate::storage::{FileMarks, Storage};
use crate::watcher::{create_watcher, event_path, poll_batch, FileEvent, WatcherConfig};

use super::cache_client::CacheClient;
use super::config::{IndexerSection, PathEntry};
use super::ipc::{PathStatus, Progress, UnreadFiles, UNREAD_NAMES_MAX};
use super::lock;
use super::state::DaemonState;

/// Название режима хранилища для журнала. Пользователю, приславшему журнал,
/// важно видеть, работала база в памяти или на диске: от этого зависят и
/// расход памяти, и поведение при обрыве.
fn storage_mode_ru(mode: &crate::storage::memory::StorageMode) -> &'static str {
    match mode {
        crate::storage::memory::StorageMode::InMemory => "в оперативной памяти",
        crate::storage::memory::StorageMode::Disk => "на диске",
    }
}

/// Есть ли в базе хоть одна запись о файле.
///
/// По наличию файла судить нельзя: сервер выдачи при старте создаёт пустые
/// базы для всех местных папок, чтобы открыть их только на чтение до первой
/// индексации. Такая пустышка от настоящей базы по имени и размеру не
/// отличается, и демон принимал первичную индексацию за сверку изменений —
/// врал в журнале и открывал базу сразу на диске вместо памяти.
fn db_has_data(db_path: &std::path::Path) -> bool {
    if !db_path.exists() {
        return false;
    }
    let Ok(storage) = Storage::open_file_readonly(db_path) else {
        // Файл нечитаем или это ещё не база — данных в нём для нас нет.
        return false;
    };
    storage
        .conn()
        .query_row("SELECT EXISTS(SELECT 1 FROM files)", [], |row| {
            row.get::<_, i64>(0)
        })
        .map(|exists| exists != 0)
        .unwrap_or(false)
}

/// Базу, которую SQLite считает повреждённой, отложить в `index.db.damaged`: дальше
/// индекс строится заново из исходников. Раньше папка оставалась в ошибке, пока
/// `.code-index` не удалят вручную (#231).
fn set_aside_damaged_base(db_path: &std::path::Path) -> anyhow::Result<()> {
    if !db_path.exists() {
        return Ok(());
    }
    let read = Storage::open_file_readonly(db_path).and_then(|storage| {
        storage
            .conn()
            .query_row("SELECT EXISTS(SELECT 1 FROM files)", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(anyhow::Error::from)
    });
    let Err(error) = read else { return Ok(()) };
    let damaged = error.chain().any(|cause| {
        matches!(
            cause
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code),
            Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
        )
    });
    // Занята, нет прав, ещё не создана до конца — не повод убирать файл.
    if !damaged {
        return Ok(());
    }
    let aside = db_path.with_extension("db.damaged");
    std::fs::rename(db_path, &aside).with_context(|| {
        format!(
            "база {} повреждена, и отложить её не удалось: удалите папку .code-index",
            db_path.display()
        )
    })?;
    for tail in ["-wal", "-shm"] {
        let mut name = db_path.as_os_str().to_owned();
        name.push(tail);
        let _ = std::fs::remove_file(name);
    }
    tracing::error!(
        "база {} повреждена ({error:#}): отложена в {}, индекс строится заново",
        db_path.display(),
        aside.display()
    );
    Ok(())
}

/// Что делать циклу слежения после обработки пакета.
enum BatchStep {
    /// Пакет отработан (успешно или с отмеченной ошибкой) — ждём следующий.
    Continue,
    /// Дальше работать нельзя: транзакцию начать не удалось. Воркер выходит,
    /// сторож в runner поднимет его со свежим соединением.
    Stop,
}

/// Неизменная обвязка воркера: всё, что нужно обработке пакета, кроме самого
/// пакета и хранилища. Ссылки, а не владение — цикл слежения владеет этими
/// значениями и переиспользует их от пакета к пакету.
struct BatchContext<'a> {
    path: &'a PathBuf,
    entry: &'a PathEntry,
    state: &'a DaemonState,
    registry: &'a ParserRegistry,
    max_code_file_size: usize,
    repo_language: Option<&'a str>,
    /// Дополнительные текстовые расширения из настроек проекта.
    extra_text_extensions: &'a [String],
    resolved_processor: Option<&'a Arc<dyn LanguageProcessor>>,
    cache_client: Option<&'a Arc<CacheClient>>,
    /// Настройки индексации папки — нужны, когда пачка велика и её выгоднее
    /// обработать полным проходом, а не по одному файлу.
    index_config: &'a IndexConfig,
    /// Когда последний раз предупреждали о не схлопнутом журнале WAL. Чужое
    /// чтение может держаться часами, а предупреждение — на каждую пачку: без
    /// этой отметки журнал демона утонул бы в одинаковых строках.
    wal_warned_at: &'a std::cell::Cell<Option<std::time::Instant>>,
    stop: &'a AtomicBool,
}

struct ApplyContext<'a> {
    root: &'a Path,
    registry: &'a ParserRegistry,
    max_code_file_size: usize,
    max_file_size: usize,
    repo_language: Option<&'a str>,
    extra_text_extensions: &'a [String],
    exclude_dirs: &'a [String],
}

pub(crate) struct WorkerOptions {
    pub initial_limiter: Option<Arc<Semaphore>>,
    pub indexer_section: IndexerSection,
    pub processor_registry: Option<Arc<ProcessorRegistry>>,
    pub cache_client: Option<Arc<CacheClient>>,
}

/// Паузы перед повторной попыткой прочитать занятый файл, в секундах. Длина
/// массива — и есть число частых повторов: в сумме они покрывают выгрузку
/// примерно на две минуты. Всё это время папка в `error`.
const BUSY_RETRY_DELAYS_SEC: [u64; 5] = [2, 5, 15, 30, 60];

/// Как часто перечитывать файл, когда частые повторы исчерпаны. Папка к этому
/// времени снова отвечает, а файл назван в списке непрочитанных (issue #195).
const UNREAD_RETRY_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// Сколько имён не применённых файлов называть в сводке по пакету. На сломанной
/// выгрузке их тысячи, и полный список утопил бы журнал; точное их число
/// остаётся в счётчике «сбоев N».
const STUCK_NAMES_IN_SUMMARY: usize = 5;

/// Отложенный повтор по одному файлу.
struct BusyRetry {
    /// Что повторяем — то же событие, что пришло от наблюдателя.
    event: FileEvent,
    /// Сколько попыток уже сделано, считая первую. По нему берётся пауза.
    attempts: usize,
    /// Когда пробовать снова.
    due: std::time::Instant,
    /// Папка этот файл больше не ждёт: она отвечает, а файл назван в списке
    /// непрочитанных. Снимается только вместе с записью, когда файл прочитан.
    released: bool,
}

/// Непрочитанные файлы папки: путь → отложенный повтор. По всей очереди, а не по
/// последней пачке, решается, готова ли папка.
type RetryQueue = std::collections::HashMap<PathBuf, BusyRetry>;

/// Обработать один пакет событий файловой системы: пометить пути «грязными» в
/// кэше выдачи, применить каждое событие, зафиксировать транзакцию, пересобрать
/// надстройку по изменившимся файлам, сбросить кэш и выставить итоговый статус.
///
/// Вынесено из `run_worker` (находка G-2): цикл слежения теперь читается как
/// «взять пакет → обработать → решить, продолжать ли», а сама обработка стала
/// самостоятельной единицей.
///
/// События, которые не применились из-за занятого файла, ложатся в `queue` на
/// повтор; итоговый статус учитывает всю очередь.
fn process_batch(
    ctx: &BatchContext<'_>,
    storage: &mut Storage,
    batch: &[FileEvent],
    queue: &mut RetryQueue,
) -> BatchStep {
    // Ранний mark-dirty (#1471): сообщаем cache-ci об изменённых путях с
    // observed-mtime ДО переразбора/commit. Это даёт прокси сразу пометить
    // зависимые записи «грязными» и не отдавать их как HIT, пока индекс не
    // догнал диск. В дополнение к invalidate после commit (ниже); снимается
    // сверкой mtime на стороне cache-ci. Best-effort.
    if let Some(cc) = ctx.cache_client {
        if !cc.is_empty() {
            let dirty = collect_dirty_paths(ctx.path, batch);
            if !dirty.is_empty() {
                let cc_clone = cc.clone();
                let repo = ctx.entry.effective_alias();
                tokio_block_on(async move {
                    cc_clone.mark_dirty_files(&repo, &dirty).await;
                });
            }
        }
    }

    let batch_started = std::time::Instant::now();
    let batch_started_local = crate::logging::local_hms();
    crate::logging::stages_reset();
    // Сколько заняла надстройка целиком — для раскладки в итоге, как у полной
    // индексации. Ноль означает, что её не трогали.
    let mut extras_ms: u128 = 0;

    tokio_block_on(async {
        ctx.state
            .set_status(ctx.path, PathStatus::ReindexingBatch)
            .await;
        ctx.state
            .set_progress(ctx.path, Progress::new(0, batch.len()))
            .await;
    });

    let batch_len = batch.len();
    // Наблюдатель сообщил о возможной потере событий: какие файлы изменились,
    // неизвестно, и сверить их может только полный проход (issue #112).
    // Повторные сигналы в одной пачке уже слиты в один по пути корня.
    if let Some(reason) = rescan_reason(batch) {
        tracing::warn!(
            "[{}] {} — запускаю догоняющую сверку всего дерева",
            ctx.path.display(),
            reason
        );
        return process_batch_full_pass(
            ctx,
            storage,
            batch,
            queue,
            batch_started,
            batch_started_local,
        );
    }
    let batch = &deletions_checked_on_disk(ctx.path, batch)[..];
    // Каким двигателем обрабатывать пачку. Пофайловый путь идёт в один поток и
    // пишет при живых индексах — на файл он в разы дороже полного прохода,
    // который читает и разбирает параллельно, а вставляет пакетно, сняв
    // индексы. На правке нескольких файлов дешевле первый, на массовом
    // обновлении — второй. Замер на типовой торговой конфигурации: пачка в
    // 3 437 файлов пофайлово — 2 мин 50 с, полный проход по всем 57 072 —
    // 1 мин 51 с.
    let (inside, replaced) = expand_folders(ctx, storage, batch);
    if batch_len + inside.len() + replaced.len() > ctx.index_config.bulk_batch_threshold {
        // Кеш сбрасывается по путям файлов, путь папки ему ничего не говорит.
        let files: Vec<FileEvent> = batch
            .iter()
            .cloned()
            .chain(inside)
            .chain(replaced)
            .collect();
        return process_batch_full_pass(
            ctx,
            storage,
            &files,
            queue,
            batch_started,
            batch_started_local,
        );
    }

    // Начало обработки отмечаем прямо: сколько файлов и каким путём идём.
    // Иначе выбор пути виден лишь по косвенным признакам, а между строкой о
    // числе файлов и первым отчётом надстройки — полминуты тишины. Черту
    // здесь не ставим: она уже стоит перед строкой о собранных изменениях.
    tracing::info!(
        "[{}] начата частичная индексация: изменившихся файлов {} — обрабатываю пофайлово \
         (порог перехода на пакетную обработку: {} файлов)",
        ctx.path.display(),
        batch_len,
        ctx.index_config.bulk_batch_threshold
    );

    if let Err(e) = storage.begin_batch() {
        tracing::error!(
            "[{}] не удалось начать транзакцию пакета: {}",
            ctx.path.display(),
            e
        );
        // Транзакцию начать не удалось — данные батча НЕ применены. Не выдаём
        // Ready (был бы ложный «готово» на старом срезе). Помечаем Error и
        // выходим из воркера: сторож в runner перезапустит его со свежим
        // соединением (лечит и возможное залипание открытой транзакции).
        tokio_block_on(async {
            ctx.state
                .set_error(
                    ctx.path,
                    "не удалось начать транзакцию батча — воркер перезапускается",
                )
                .await;
        });
        return BatchStep::Stop;
    }

    // Отметка фиксируется вместе с файлами пакета (#159). Прежняя говорит, что
    // надстройка отстала ещё до него: точечного обновления тогда мало.
    let mut extras_behind = false;
    if ctx.resolved_processor.is_some() {
        match storage.extras_stale().and_then(|stale| {
            storage.mark_extras_stale()?;
            Ok(stale)
        }) {
            Ok(stale) => extras_behind = stale,
            Err(e) => tracing::warn!("[{}] {:#}", ctx.path.display(), e),
        }
    }

    let apply_started = std::time::Instant::now();
    crate::logging::stage_begin("применение изменившихся файлов");
    let mut progress = crate::logging::Heartbeat::every_secs(5);
    let mut done = 0usize;
    // Сколько событий батча применить не удалось. Ненулевой счётчик означает
    // неполный срез: часть файлов осталась в индексе прежней версии.
    let mut failed = 0usize;
    // Из них — не прочитанных из-за занятого файла: их вызывающий повторит.
    let mut busy: Vec<FileEvent> = Vec::new();
    // Имена не применённых файлов для сводки: без них в журнале видно только
    // «сбоев N», и выяснять, какие это файлы, приходится с включённой отладкой.
    let mut stuck_names: Vec<String> = Vec::new();
    let apply_ctx = ApplyContext {
        root: ctx.path,
        registry: ctx.registry,
        max_code_file_size: ctx.max_code_file_size,
        max_file_size: ctx.index_config.max_file_size,
        repo_language: ctx.repo_language,
        extra_text_extensions: ctx.extra_text_extensions,
        exclude_dirs: &ctx.index_config.exclude_dirs,
    };
    for event in &replaced {
        if apply_event(storage, event, &apply_ctx) != ApplyOutcome::Applied {
            failed += 1;
            remember_stuck(&mut stuck_names, ctx.path, event, "не применён");
        }
    }
    for event in batch {
        if ctx.stop.load(Ordering::Acquire) {
            break;
        }
        match apply_event(storage, event, &apply_ctx) {
            ApplyOutcome::Applied => {}
            ApplyOutcome::Failed => {
                failed += 1;
                remember_stuck(&mut stuck_names, ctx.path, event, "не применён");
            }
            ApplyOutcome::Busy => {
                failed += 1;
                busy.push(event.clone());
                remember_stuck(&mut stuck_names, ctx.path, event, "ждёт повтора");
            }
        }
        done += 1;
        if done.is_multiple_of(50) || done == batch_len {
            tokio_block_on(async {
                ctx.state
                    .set_progress(ctx.path, Progress::new(done, batch_len))
                    .await;
            });
        }
        // Отчёт в журнал раз в несколько секунд: без него от начала обработки
        // до первой строки надстройки стоит тишина в десятки секунд, и по
        // журналу не отличить работу от остановки.
        if progress.due() {
            tracing::info!(
                "[{}] разобрано и записано {} из {} изменившихся файлов",
                ctx.path.display(),
                done,
                batch_len
            );
        }
    }

    let mut expanded;
    let processed_batch = if inside.is_empty() && replaced.is_empty() {
        &batch[..done]
    } else {
        // На месте прежнего файла теперь папка: надстройке нужно удаление файла, а
        // событие о самой папке ей ничего не говорит.
        let gone: std::collections::HashSet<_> = replaced.iter().map(event_path).collect();
        expanded = batch[..done]
            .iter()
            .filter(|ev| !gone.contains(event_path(ev)))
            .cloned()
            .collect::<Vec<_>>();
        let mut paths: std::collections::HashSet<_> =
            expanded.iter().map(|ev| event_path(ev).clone()).collect();
        expanded.extend(
            inside
                .into_iter()
                .chain(replaced)
                .filter(|ev| paths.insert(event_path(ev).clone())),
        );
        &expanded[..]
    };

    // Этапы ядра пофайлово отмечает `apply_event` — те же имена, что при полной
    // индексации. Здесь остаётся проставить, сколько файлов прошло через них.
    let applied = crate::logging::plural(done as u64, "файл", "файла", "файлов");
    let applied = if failed > 0 {
        format!("{}, сбоев {}", applied, failed)
    } else {
        applied
    };
    crate::logging::stage_set_detail("разбор файлов", applied.clone());
    crate::logging::stage_set_detail("запись в базу", applied);
    let _ = apply_started;

    // Имена — обычным уровнем, не отладкой: без них по журналу не понять, какой
    // именно файл отстал, а включать отладку задним числом уже поздно.
    if !stuck_names.is_empty() {
        let more = failed - stuck_names.len();
        tracing::warn!(
            "[{}] не применены файлы: {}{}",
            ctx.path.display(),
            stuck_names.join(", "),
            if more > 0 {
                format!(" и ещё {}", more)
            } else {
                String::new()
            }
        );
    }

    // Файлы применены: снять отметку об этапе и обнулить счётчик. Иначе строка
    // состояния демона продолжает показывать «применение файлов, 2000/2000
    // (100 %)», пока идёт надстройка, — то есть врёт о том, чем папка занята.
    crate::logging::stage_begin("фиксация изменений");
    tokio_block_on(async {
        ctx.state.set_progress(ctx.path, Progress::new(0, 0)).await;
    });

    let commit_started = std::time::Instant::now();
    let commit_ok = match storage.commit_batch() {
        Ok(()) => true,
        Err(e) => {
            tracing::error!(
                "[{}] не удалось зафиксировать пакет: {}",
                ctx.path.display(),
                e
            );
            // Фиксация не удалась — данных батча в базе НЕТ. Откатываем, чтобы
            // соединение не осталось с открытой транзакцией (SQLITE_BUSY на
            // COMMIT её не снимает) и следующий begin_batch не упал.
            if let Err(re) = storage.rollback_batch() {
                tracing::error!(
                    "[{}] откат после несостоявшейся фиксации не удался: {}",
                    ctx.path.display(),
                    re
                );
            }
            false
        }
    };

    // Фиксация транзакции — часть записи в базу, отдельным этапом её не выносим:
    // при полной индексации она тоже внутри «записи в базу».
    crate::logging::stage_add("запись в базу", commit_started.elapsed());
    crate::logging::stage_idle();

    // Пересобрался ли слой extras для этого батча. Провал означает, что тела
    // функций свежие, а граф вызовов и связи данных отстают — такой срез
    // нельзя объявлять готовым.
    let mut extras_ok = true;

    // 8a. Инкрементальное обновление extras-слоя (граф вызовов, data_links,
    //     структура объектов, формы, подписки) для файлов этого батча.
    //     Базовый индекс уже закоммичен (calls/AST/file_contents свежие),
    //     поэтому slice-rebuild графа из `calls` корректен. Для
    //     универсальных языков — no-op (default-impl trait'а). Функция ведёт
    //     свои BEGIN/COMMIT внутри, поэтому вызывается после commit_batch.
    if commit_ok {
        if let Some(proc) = ctx.resolved_processor {
            if failed == 0 && done == batch_len && waiting_files(queue) == 0 {
                // COMMIT уже открыл читателям ядро, но граф пока ещё не пересчитан.
                tokio_block_on(async {
                    ctx.state
                        .set_status(ctx.path, PathStatus::ReindexingExtras)
                        .await;
                });
            }
            let mut changed_paths: Vec<PathBuf> = Vec::new();
            let mut deleted_paths: Vec<PathBuf> = Vec::new();
            for event in processed_batch {
                match event {
                    FileEvent::Modified(p) | FileEvent::Created(p) => changed_paths.push(p.clone()),
                    FileEvent::Deleted(p) => deleted_paths.push(p.clone()),
                    // Сверка всего дерева идёт полным проходом, сюда не попадает.
                    FileEvent::Rescan(..) => {}
                }
            }
            let t0 = std::time::Instant::now();
            let updated = if extras_behind {
                tracing::info!(
                    "[{}] надстройка пересобирается целиком: прошлое обновление не завершено",
                    ctx.path.display()
                );
                proc.index_extras(ctx.path, storage)
            } else {
                proc.index_extras_for_files(ctx.path, storage, &changed_paths, &deleted_paths)
            };
            match updated.and_then(|()| storage.clear_extras_stale()) {
                Ok(()) => tracing::info!(
                    "[{}] надстройка обновлена {} за {} мс (изменено {}, удалено {})",
                    ctx.path.display(),
                    if extras_behind {
                        "целиком"
                    } else {
                        "точечно"
                    },
                    t0.elapsed().as_millis(),
                    changed_paths.len(),
                    deleted_paths.len()
                ),
                Err(e) => {
                    tracing::warn!(
                        "[{}] точечное обновление надстройки процессора «{}» упало: {}. \
                         Базовая индексация при этом сохранена.",
                        ctx.path.display(),
                        proc.name(),
                        e
                    );
                    extras_ok = false;
                }
            }
            extras_ms = t0.elapsed().as_millis();
        }
    }

    finish_batch(
        ctx,
        storage,
        processed_batch,
        queue,
        BatchResult {
            commit_ok,
            failed,
            busy,
            batch_len: done,
            extras_ok,
            extras_ms,
            started: batch_started,
            started_local: batch_started_local,
        },
    )
}

/// Раскрыть события на папки до событий на файлы внутри.
///
/// Папку, которую создали, переименовали или удалили, ОС отдаёт одним событием.
/// Ядро раскрывает её само, а надстройке и сбросу кэша нужны сами файлы: по
/// пути папки они ничего не находят. Второй список - файлы индекса, которых на
/// диске больше нет, потому что путь занял другой файл или папка (#193): их
/// удаление ещё надо применить, своих событий они не пришлют. От «удалили и тут же
/// создали» в пачке остаётся только «создали».
fn expand_folders(
    ctx: &BatchContext<'_>,
    storage: &Storage,
    batch: &[FileEvent],
) -> (Vec<FileEvent>, Vec<FileEvent>) {
    let mut inside = Vec::new();
    let mut replaced = Vec::new();
    for event in batch {
        use crate::watcher::EntryKind;
        match event {
            FileEvent::Deleted(path) => inside.extend(
                indexed_children(storage, ctx.path, path)
                    .into_iter()
                    .map(FileEvent::Deleted),
            ),
            FileEvent::Created(path) | FileEvent::Modified(path) => {
                match crate::watcher::entry_kind_in_root(ctx.path, path) {
                    EntryKind::Dir => {
                        if indexed_file(storage, ctx.path, path) {
                            replaced.push(FileEvent::Deleted(path.clone()));
                        }
                        replaced.extend(
                            indexed_children(storage, ctx.path, path)
                                .into_iter()
                                .filter(|child| {
                                    crate::watcher::entry_kind_in_root(ctx.path, child)
                                        == EntryKind::Missing
                                })
                                .map(FileEvent::Deleted),
                        );
                        inside.extend(
                            files_in_dir(ctx.path, path, &ctx.index_config.exclude_dirs)
                                .into_iter()
                                .map(FileEvent::Created),
                        );
                    }
                    // Файл встал на место папки: внутри него других файлов нет.
                    EntryKind::File => replaced.extend(
                        indexed_children(storage, ctx.path, path)
                            .into_iter()
                            .map(FileEvent::Deleted),
                    ),
                    _ => {}
                }
            }
            FileEvent::Rescan(..) => {}
        }
    }
    (inside, replaced)
}

/// Лежит ли сам путь в индексе файлом.
fn indexed_file(storage: &Storage, root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|rel| {
        let key = rel.to_string_lossy().replace('\\', "/");
        storage
            .get_file_id_by_path(&key)
            .is_ok_and(|id| id.is_some())
    })
}

/// Файлы, которые индекс знает внутри папки `dir`. Для пути, который сам лежит
/// в индексе файлом, - пусто.
fn indexed_children(storage: &Storage, root: &Path, dir: &Path) -> Vec<PathBuf> {
    let Ok(rel) = dir.strip_prefix(root) else {
        return Vec::new();
    };
    let key = rel.to_string_lossy().replace('\\', "/");
    if key.is_empty()
        || !storage
            .get_file_id_by_path(&key)
            .is_ok_and(|id| id.is_none())
    {
        return Vec::new();
    }
    // Двоичный диапазон: за косой чертой сразу идёт ноль.
    let Ok(mut stmt) = storage
        .conn()
        .prepare_cached("SELECT path FROM files WHERE path>=?1 AND path<?2")
    else {
        return Vec::new();
    };
    stmt.query_map(
        rusqlite::params![format!("{key}/"), format!("{key}0")],
        |row| row.get::<_, String>(0),
    )
    .map(|paths| paths.flatten().map(|p| root.join(p)).collect())
    .unwrap_or_default()
}

/// Файлы папки `dir` на диске, рекурсивно - по тем же правилам, по которым её
/// раскрывает [`apply_dir_scan`]: без исключённых каталогов и без ссылок.
fn files_in_dir(root: &Path, dir: &Path, exclude_dirs: &[String]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if dir_path_excluded(root, dir, exclude_dirs) {
        return files;
    }
    let mut queue = vec![dir.to_path_buf()];
    while let Some(dir) = queue.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            match crate::watcher::entry_kind(&path) {
                crate::watcher::EntryKind::Dir => {
                    if !dir_name_excluded(&entry.file_name().to_string_lossy(), exclude_dirs) {
                        queue.push(path);
                    }
                }
                crate::watcher::EntryKind::File => files.push(path),
                _ => {}
            }
        }
    }
    files
}

/// Обработать большую пачку изменений полным проходом.
///
/// Пофайловый путь применяет события по одному, в один поток и при живых
/// индексах — на массовом обновлении это в разы дороже полного прохода, где
/// чтение, хеширование и разбор идут по всем ядрам, а вставка выполняется
/// пакетно со снятыми индексами. Отбор изменившихся полный проход делает сам
/// (по времени и размеру файла), поэтому список событий ему не нужен — он
/// остаётся только для сброса кэша выдачи.
///
/// Надстройка здесь тоже пересобирается целиком: на таком объёме точечное
/// обновление дороже (замер: 3 437 файлов точечно — 1 мин 59 с против 54 с
/// полного пересбора по всей конфигурации).
fn process_batch_full_pass(
    ctx: &BatchContext<'_>,
    storage: &mut Storage,
    batch: &[FileEvent],
    queue: &mut RetryQueue,
    batch_started: std::time::Instant,
    batch_started_local: String,
) -> BatchStep {
    let batch_len = batch.len();
    tracing::info!(
        "[{}] начата частичная индексация: изменившихся файлов {} — обрабатываю пакетно \
         (порог перехода на пакетную обработку: {} файлов, превышен): обход всего дерева, \
         разбор в несколько потоков, запись пачками; переписываются только изменившиеся \
         файлы, надстройка пересобирается целиком",
        ctx.path.display(),
        batch_len,
        ctx.index_config.bulk_batch_threshold
    );

    // Сборщик надстройки участвует только в полном разборе — здесь он уместен
    // ровно так же, как при индексации на старте демона.
    let parse_collector = ctx
        .resolved_processor
        .and_then(|proc| proc.parse_collector());
    let mut busy: Vec<FileEvent> = Vec::new();
    let core_ok = {
        // Откладывать полнотекст здесь незачем: папка закрыта до конца прохода,
        // а отложенная сборка переписывает указатель по всем текстовым файлам
        // (замер на 57 тыс. файлов: 27,5 с против 19,8 с синхронно).
        let mut index_config = ctx.index_config.clone();
        index_config.defer_fts = false;
        let mut indexer = Indexer::with_config(storage, index_config);
        match indexer.full_reindex_with_collector_and_stop(
            ctx.path,
            false,
            parse_collector.as_deref(),
            Some(ctx.stop),
        ) {
            Ok(result) => {
                tracing::info!(
                    "[{}] пакетная обработка закончена: просмотрено {} файлов — записано {}, \
                     без изменений {}, не индексируется {}, удалено {}",
                    ctx.path.display(),
                    result.files_scanned,
                    result.files_indexed,
                    result.files_skipped,
                    result.files_not_indexable,
                    result.files_deleted
                );
                busy = report_pass_errors(ctx.path, &result);
                // Проход прочитал всё дерево: ждать осталось только его список.
                let unread: std::collections::HashSet<_> = busy.iter().map(event_path).collect();
                queue.retain(|p, _| unread.contains(p));
                true
            }
            Err(e) => {
                tracing::error!(
                    "[{}] пакетная обработка пачки изменений не удалась: {}",
                    ctx.path.display(),
                    e
                );
                false
            }
        }
    };

    if ctx.stop.load(Ordering::Acquire) {
        mark_incomplete(storage, ctx.path);
        return BatchStep::Stop;
    }

    // Отметка «не собран» осталась от оборванной досборки на старте — проход её
    // не снимает (хранилище по ней пропускает полнотекст). Дособираем до
    // надстройки, иначе `search_*` закрыты до перезапуска демона.
    if core_ok && storage.fts_build_pending() {
        build_deferred_fts(storage, ctx.path);
    }

    let mut extras_ok = true;
    let mut extras_ms: u128 = 0;
    if core_ok {
        if let Some(proc) = ctx.resolved_processor {
            let t0 = std::time::Instant::now();
            crate::logging::stage_begin("надстройка целиком");
            match proc
                .index_extras(ctx.path, storage)
                .and_then(|()| storage.clear_extras_stale())
            {
                Ok(()) => tracing::info!(
                    "[{}] надстройка пересобрана целиком за {} мс",
                    ctx.path.display(),
                    t0.elapsed().as_millis()
                ),
                Err(e) => {
                    tracing::warn!(
                        "[{}] полный пересбор надстройки процессора «{}» упал: {}. \
                         Базовая индексация при этом сохранена.",
                        ctx.path.display(),
                        proc.name(),
                        e
                    );
                    extras_ok = false;
                }
            }
            extras_ms = t0.elapsed().as_millis();
            // Отдельным этапом надстройку в раскладку не добавляем: её слои уже
            // перечислены выше, а общее время стоит в итоговой строке. Строка
            // «надстройка целиком» была суммой предыдущих и читалась как
            // двойной счёт.
            crate::logging::stage_idle();
        }
    }

    finish_batch(
        ctx,
        storage,
        batch,
        queue,
        BatchResult {
            commit_ok: core_ok,
            // Из сбоев по отдельным файлам полный проход различает только
            // непрочитанные.
            failed: busy.len(),
            busy,
            batch_len,
            extras_ok,
            extras_ms,
            started: batch_started,
            started_local: batch_started_local,
        },
    )
}

/// Итоги обработки пачки — всё, что нужно завершающему шагу.
struct BatchResult {
    commit_ok: bool,
    failed: usize,
    /// Те из `failed`, что не прочитаны из-за занятого файла: они уходят в
    /// очередь повторов.
    busy: Vec<FileEvent>,
    batch_len: usize,
    extras_ok: bool,
    extras_ms: u128,
    started: std::time::Instant,
    started_local: String,
}

/// Завершить обработку пачки: сбросить кэш выдачи, выставить статус папки,
/// схлопнуть журнал WAL и напечатать сводку.
///
/// Порядок важнее содержания: после COMMIT текстовые инструменты уже отвечают
/// по ядру, а инструменты надстройки ждут полной готовности. Схлопывание WAL
/// этого ожидания не стоит — данные видны сразу после COMMIT.
///
/// Общий хвост для обоих путей — пофайлового и полного прохода: различаются
/// они только тем, как применяли изменения, а заканчиваются одинаково.
fn finish_batch(
    ctx: &BatchContext<'_>,
    storage: &mut Storage,
    batch: &[FileEvent],
    queue: &mut RetryQueue,
    res: BatchResult,
) -> BatchStep {
    let BatchResult {
        commit_ok,
        failed,
        mut busy,
        batch_len,
        extras_ok,
        extras_ms,
        started: batch_started,
        started_local: batch_started_local,
    } = res;
    let not_applied = failed - busy.len();

    // Event-based cache invalidation (v0.9.1+): после успешного commit
    // отправляем cache-ci список затронутых относительных путей. Если
    // commit упал — invalidate не шлём (новых данных в индексе нет;
    // cache-ci пусть отдаёт что было, TTL подстрахует).
    if commit_ok {
        if let Some(cc) = ctx.cache_client {
            if !cc.is_empty() {
                let paths_to_invalidate = collect_invalidate_paths(ctx.path, batch);
                if rescan_reason(batch).is_some() {
                    let cc_clone = cc.clone();
                    let repo = ctx.entry.effective_alias();
                    tokio_block_on(async move {
                        cc_clone.invalidate_repo(&repo).await;
                    });
                } else if !paths_to_invalidate.is_empty() {
                    let cc_clone = cc.clone();
                    let repo = ctx.entry.effective_alias();
                    let trigram_enabled = storage.code_trigrams_enabled();
                    tokio_block_on(async move {
                        if trigram_enabled {
                            // External caches may only implement file-level
                            // invalidation for responses with file dependencies.
                            tokio::join!(
                                cc_clone.invalidate_files(&repo, &paths_to_invalidate),
                                cc_clone.invalidate_repo(&repo)
                            );
                        } else {
                            cc_clone.invalidate_files(&repo, &paths_to_invalidate).await;
                        }
                    });
                }
            }
        }
    }

    // Батч отработан. Ready выставляем ТОЛЬКО если прошли ВСЕ три шага:
    // применение каждого события, фиксация транзакции и пересборка extras.
    // Провал любого из них означает неполный срез, а Ready на нём — ложное
    // «готово»: сервер выдачи начал бы отдавать устаревшее как актуальное.
    //
    // Непрочитанные файлы считаются по всей очереди: удачная правка другого
    // файла не делает готовой папку, где ещё ждут прежнего (issue #195).
    if !commit_ok {
        // Ничего не применено: кто ждал повтора, ждёт дальше.
        let waiting: Vec<FileEvent> = batch
            .iter()
            .filter(|e| queue.contains_key(event_path(e)))
            .filter(|e| !busy.iter().any(|b| event_path(b) == event_path(e)))
            .cloned()
            .collect();
        busy.extend(waiting);
    }
    note_busy_retries(queue, batch, busy, std::time::Instant::now(), ctx.path);
    let outcome = batch_outcome(
        commit_ok,
        not_applied,
        waiting_files(queue),
        batch_len,
        extras_ok,
    );

    // Статус — ДО схлопывания журнала. Данные читателям видны сразу после
    // COMMIT, а схлопывание чужого чтения может и не дождаться: держать на
    // нём клиента, который до этого видел «применяется батч изменений», не за
    // что. `outcome` разбираем по ссылке — для сводки он нужен и ниже, а текст
    // ошибки уходит в состояние копией.
    let unread = unread_files(queue, ctx.path);
    tokio_block_on(async {
        ctx.state.set_unread_files(ctx.path, unread).await;
        match &outcome {
            Ok(()) => ctx.state.set_status(ctx.path, PathStatus::Ready).await,
            Err(msg) => ctx.state.set_error(ctx.path, msg.clone()).await,
        }
    });

    // В disk-режиме (а worker сюда попадает всегда в disk после reopen на шаге 7)
    // flush_to_disk через Connection::backup() — бесполезное копирование БД самой
    // в себя, WAL не уменьшает. checkpoint_truncate реально схлопывает WAL.
    // Зовём его без ожидания: сервер выдачи обычно держит открытое чтение, и
    // штатный checkpoint простаивал бы до busy_timeout (5 с) на каждой правке,
    // задерживая «готово». Переносим в базу всё, что пускают сейчас, и уходим —
    // оставшиеся страницы доедут следующим схлопыванием.
    let wal_started = std::time::Instant::now();
    match storage.checkpoint_truncate_nowait() {
        Err(e) => tracing::warn!(
            "[{}] схлопывание журнала WAL не удалось: {}",
            ctx.path.display(),
            e
        ),
        Ok((wal_busy, log_frames, done_frames)) => {
            let now = std::time::Instant::now();
            if wal_warning_due(wal_busy, log_frames, ctx.wal_warned_at.get(), now) {
                tracing::warn!(
                    "[{}] журнал WAL не схлопнут: в журнале {} страниц, перенесено в базу {} — \
                     базу держит чужое незакрытое чтение (обычно сервер выдачи); на статус \
                     папки это не влияет, журнал схлопнется, когда чтение закроют",
                    ctx.path.display(),
                    log_frames,
                    done_frames
                );
                ctx.wal_warned_at.set(Some(now));
            }
        }
    }
    // Схлопывание журнала WAL — то же самое, что «сброс на диск» у полной
    // индексации: отдельным этапом не выносим, показываем в итоговой строке.
    let flush_ms = wal_started.elapsed().as_millis();

    // Сводка того же вида, что у первичной индексации: начало, этапы, конец.
    // Печатается при любой настройке подробности.
    let stages = crate::logging::stages_take();
    let whole_ms = batch_started.elapsed().as_millis();
    let core_ms = stages
        .iter()
        .filter(|s| CORE_STAGES.contains(&s.name))
        .map(|s| s.dur.as_millis())
        .sum::<u128>();
    let mut parts = vec![format!("ядро {}", crate::logging::human_ms(core_ms))];
    if extras_ms > 0 {
        parts.push(format!(
            "надстройка {}",
            crate::logging::human_ms(extras_ms)
        ));
    }
    parts.push(format!(
        "сброс на диск {}",
        crate::logging::human_ms(flush_ms)
    ));

    tracing::info!(
        target: crate::logging::SUMMARY_TARGET,
        "[{}] частичная индексация, начало {}",
        ctx.path.display(),
        batch_started_local
    );
    for line in crate::logging::stages_block(&stages) {
        tracing::info!(target: crate::logging::SUMMARY_TARGET, "[{}] {}", ctx.path.display(), line);
    }
    match &outcome {
        Ok(()) => tracing::info!(
            target: crate::logging::SUMMARY_TARGET,
            "[{}] конец, обработано {} за {} ({}), режим хранилища на диске, память демона {}",
            ctx.path.display(),
            crate::logging::plural(batch_len as u64, "файл", "файла", "файлов"),
            crate::logging::human_ms(whole_ms),
            parts.join(", "),
            crate::logging::memory_note()
        ),
        Err(msg) => tracing::warn!(
            target: crate::logging::SUMMARY_TARGET,
            "[{}] конец, обработано НЕ ПОЛНОСТЬЮ: {} (сбоев {}), за {} ({}) — {}",
            ctx.path.display(),
            crate::logging::plural(batch_len as u64, "файл", "файла", "файлов"),
            failed,
            crate::logging::human_ms(whole_ms),
            parts.join(", "),
            msg
        ),
    }

    crate::logging::stage_idle();

    BatchStep::Continue
}

/// Записать причину остановки воркера: сначала в журнал, потом в состояние папки.
///
/// Раньше причина уходила ТОЛЬКО в состояние. Снаружи это выглядело так: воркер
/// молча возвращается, сторож перезапускает его пять раз за минуту и помечает
/// папку сбойной — в журнале при этом ни слова о том, что именно случилось, а
/// текст в состоянии перетирается сообщением сторожа о перезапусках.
fn fail_worker(state: &DaemonState, path: &Path, reason: String) {
    tracing::error!("[{}] воркер остановлен: {}", path.display(), reason);
    let path = path.to_path_buf();
    tokio_block_on(async {
        state.set_error(&path, reason).await;
    });
}

/// Сбросить собранную в памяти базу на диск и открыть её там.
///
/// Без удачного сброса открывать файл нельзя: в нём нет собранного, и папка стала бы
/// готовой с пустым индексом. Собранное есть только в памяти, поэтому отказ сначала
/// повторяем: файл могла держать чужая запись, место могло освободиться. `retry`
/// получает ошибку и отвечает, пробовать ли ещё.
fn move_to_disk(
    storage: Storage,
    db_path: &Path,
    mut retry: impl FnMut(&anyhow::Error) -> bool,
) -> anyhow::Result<Storage> {
    while let Err(error) = storage.flush_to_disk(db_path) {
        if !retry(&error) {
            return Err(error);
        }
    }
    drop(storage);
    Storage::open_file(db_path)
}

/// Пауза между попытками сбросить собранную базу на диск.
const FLUSH_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// Сколько ждать удачного сброса. Дольше минуты: тогда сторож не примет отказ за
/// шторм перезапусков и папка поднимется сама, когда причина уйдёт.
const FLUSH_RETRY_FOR: std::time::Duration = std::time::Duration::from_secs(70);

/// Пауза между попытками занять базу, которую держит другой писатель.
const INDEX_LOCK_RETRY: std::time::Duration = std::time::Duration::from_secs(2);

/// Занять `index.lock` папки. Пока место держит другой владелец (разовая
/// команда `index` или чужой демон), ждать с видимой причиной в состоянии
/// папки; `None` — пришла остановка или блокировку взять нельзя вовсе.
fn acquire_index_lock(
    state: &DaemonState,
    path: &Path,
    db_dir: &Path,
    shutdown_rx: &mut tokio::sync::broadcast::Receiver<()>,
    stop: &Arc<AtomicBool>,
) -> Option<lock::DaemonPidLock> {
    let mut reported = false;
    loop {
        match lock::acquire_at(db_dir.join("index.lock"), "Индексация пути") {
            Ok(guard) => {
                if reported {
                    tracing::info!("[{}] база освободилась, воркер продолжает", path.display());
                }
                return Some(guard);
            }
            Err(e) if e.downcast_ref::<lock::LockBusy>().is_some() => {
                if !reported {
                    reported = true;
                    let reason = format!("база занята другим писателем, ожидание: {e}");
                    tracing::warn!("[{}] {}", path.display(), reason);
                    let owned = path.to_path_buf();
                    tokio_block_on(async {
                        state.set_error(&owned, reason).await;
                    });
                }
            }
            Err(e) => {
                fail_worker(state, path, format!("Блокировка базы: {e:#}"));
                return None;
            }
        }
        let deadline = std::time::Instant::now() + INDEX_LOCK_RETRY;
        while std::time::Instant::now() < deadline {
            if shutdown_received(shutdown_rx, stop) {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

fn mark_incomplete(storage: &Storage, path: &Path) {
    if let Err(e) = storage.set_bulk_in_progress(true) {
        tracing::warn!(
            "[{}] не удалось отметить незавершённую индексацию: {}",
            path.display(),
            e
        );
    }
}

/// Выполнить initial reindex и запустить watcher-цикл для одной папки.
///
/// Функция блокирующая. Runner вызывает её через `spawn_blocking`. По завершении
/// (включая ошибку) статус папки уже записан в `DaemonState`.
///
/// `processor_registry` — список зарегистрированных `LanguageProcessor`-ов.
/// `None` означает «universal-only сборка» (`code-index.exe` без BSL); в этом
/// случае пропускаем `apply_schema_extensions` / `index_extras`. В сборке
/// `bsl-indexer.exe` сюда приходит registry с `BslLanguageProcessor`,
/// благодаря чему создаются специфичные таблицы (metadata_objects/...).
///
/// `cache_client` — клиент `mcp-cache-ci` для event-based invalidation
/// (этап 3, v0.9.1+). Если `None` или `is_empty()` — событийный канал не
/// используется, cache-ci работает только по TTL fallback. Если задан — после
/// каждого успешного `commit_batch()` worker асинхронно шлёт
/// `POST /invalidate {file_paths: [...]}` со списком файлов batch'а.
pub(crate) fn run_worker(
    entry: PathEntry,
    state: DaemonState,
    mut shutdown_rx: tokio::sync::broadcast::Receiver<()>,
    stop: Arc<AtomicBool>,
    options: WorkerOptions,
) {
    let WorkerOptions {
        initial_limiter,
        indexer_section,
        processor_registry,
        cache_client,
    } = options;
    if shutdown_received(&mut shutdown_rx, &stop) {
        return;
    }
    let path = match entry.path.canonicalize() {
        Ok(p) => p,
        Err(e) => {
            fail_worker(
                &state,
                &entry.path,
                format!(
                    "Не удалось разрешить путь: папки {} нет или она недоступна ({e}). \
                     Проверьте path в daemon.toml",
                    entry.path.display()
                ),
            );
            return;
        }
    };

    // 1. Открыть/создать .code-index/index.db
    let db_dir = path.join(".code-index");
    if let Err(e) = std::fs::create_dir_all(&db_dir) {
        fail_worker(&state, &path, format!("Создание .code-index/: {}", e));
        return;
    }
    let db_path = db_dir.join("index.db");

    // 1a. Один писатель на базу: та же блокировка `index.lock`, что берёт
    // разовая команда `index`. Держится до выхода из воркера — на весь срок
    // владения, включая сброс на диск, перезапуск после reload и выход по
    // ошибке. Пока базу пишет другой процесс, воркер ждёт, ничего в ней не
    // меняя, и показывает причину в состоянии папки.
    let Some(_index_lock) = acquire_index_lock(&state, &path, &db_dir, &mut shutdown_rx, &stop)
    else {
        return;
    };

    // 2. Загрузить конфигурацию проекта (для exclude_dirs, debounce и т.п.)
    let mut index_config = match IndexConfig::load(&path) {
        Ok(c) => c,
        Err(e) => {
            fail_worker(&state, &path, format!("Загрузка IndexConfig: {}", e));
            return;
        }
    };
    // Phase 2 (v0.8.0): эффективный лимит для file_contents.
    // Приоритет: per-path (`[[paths]].max_code_file_size_bytes`) →
    // глобальный `[indexer].max_code_file_size_bytes` → hardcoded 5 МБ.
    // Перетираем дефолт IndexConfig — переоформленные правила сильнее JSON-конфига проекта.
    index_config.max_code_file_size_bytes = entry.effective_max_code_file_size(&indexer_section);
    // Порог выбора способа обработки пачки — тем же порядком приоритета:
    // per-path → глобальный `[indexer]` → дефолт. Настройки демона сильнее
    // JSON-конфига проекта: правит их тот же человек, что и остальной daemon.toml.
    index_config.bulk_batch_threshold = entry.effective_bulk_batch_threshold(&indexer_section);
    // Бюджет одной порции полного разбора: `[indexer].chunk_budget_bytes` →
    // умолчание IndexConfig (512 МБ). Ноль отключает деление на порции.
    if let Some(budget) = indexer_section.chunk_budget_bytes {
        index_config.chunk_budget_bytes = budget;
    }
    // Язык репозитория из `[[paths]] language` — разрешает неоднозначные
    // расширения (`.h`: заголовок C или C++). Демон заполняет это поле на
    // старте автоопределением, если в конфиге его не указали.
    index_config.repo_language = entry.language.clone();
    // Полнотекст в демоне собирается после объявления готовности: папка
    // становится доступной сразу после ядра, `search_*` закрыты флагом
    // `fts_build_pending` до конца сборки (см. `Storage::build_fts_deferred`).
    index_config.defer_fts = true;
    let mut storage_config = StorageConfig {
        mode: index_config.storage_mode.clone(),
        memory_max_percent: index_config.memory_max_percent,
        // Заполним ниже, когда дойдём до открытия базы: оценка стоит пары
        // секунд обхода, и платить за неё, стоя в очереди, незачем.
        expected_bytes: 0,
    };

    // 3. Взять permit из семафора. Permit держится на всё время initial reindex,
    // включая открытие in-memory Storage — чтобы в памяти одновременно жил
    // максимум ОДИН in-memory storage (ограничено max_concurrent_initial).
    if let Some(sem) = initial_limiter.as_ref() {
        tracing::info!(
            "[{}] ожидание очереди на первичную индексацию (свободных мест {})",
            path.display(),
            sem.available_permits()
        );
    }
    let _permit = match tokio_block_on_value(acquire_initial_slot(initial_limiter, stop.clone())) {
        Ok(permit) => permit,
        Err(SlotClosed) => {
            // Семафор закрывают при остановке демона. Это штатное завершение:
            // выходим тихо. Паника здесь давала бы лишний перезапуск воркера
            // сторожем и мусорную запись в журнале, маскирующую настоящие аварии.
            tracing::info!(
                "[{}] очередь на первичную индексацию закрыта — демон останавливается, worker завершается",
                path.display()
            );
            return;
        }
    };
    if shutdown_received(&mut shutdown_rx, &stop) {
        return;
    }

    // 4. Выставить статус InitialIndexing ПОСЛЕ получения permit — иначе
    // папки-кандидаты показываются как активно индексируются, хотя на самом
    // деле ждут своей очереди.
    tokio_block_on(async {
        state.set_unread_files(&path, None).await;
        state.set_status(&path, PathStatus::InitialIndexing).await;
        state.set_progress(&path, Progress::new(0, 0)).await;
        // Отметить свой поток: пока он занят долгой синхронной работой,
        // сам он состояние не обновит, и строка состояния демона берёт
        // текущий этап по этой отметке.
        state.note_worker_thread(&path).await;
    });

    // 5. Открыть Storage.
    //    * Если БД уже существует — сразу disk-режим. fast-path почти ничего
    //      не пишет, нет лишнего backup memory→disk (WAL не раздувается).
    //    * Если БД новая (первый запуск на этой папке) — in-memory для
    //      скорости, потом flush на диск и reopen в disk для watcher'а.
    // Проиндексирована ли папка — по наличию записей, а не по наличию файла.
    // Пустой файл базы заранее создаёт сервер выдачи, и от порядка запуска
    // служб зависит, успеет он это сделать до старта воркера или нет (на узле
    // сети сервер стартует ПОСЛЕ демона, на рабочей станции — раньше).
    // По этому признаку выбирается и режим хранилища, и слова в журнале —
    // иначе одна и та же папка ведёт себя на двух машинах по-разному.
    if let Err(e) = set_aside_damaged_base(&db_path) {
        fail_worker(&state, &path, format!("{e:#}"));
        return;
    }
    let db_has_rows = db_has_data(&db_path);

    // Паспорт папки: по присланному журналу должно быть видно, с чем работали
    // и при каких настройках, иначе времена не с чем соотнести.
    // Окно одиночной правки в паспорт папки: при нуле режим выключен, и это
    // лучше сказать словами, а не «окно 0 мс».
    let quick_window_note = {
        let quick = entry
            .quick_window_ms
            .unwrap_or(index_config.quick_window_ms);
        if quick == 0 {
            "одиночный режим выключен".to_string()
        } else {
            format!("окно одиночной правки {} мс", quick)
        }
    };
    tracing::info!(
        "[{}] размер базы {}, настройки: порог перехода с пофайловой обработки на пакетную — \
         {} файлов, пауза после события {} мс, потолок сбора {} мс, {}, транзакция записи {} файлов",
        path.display(),
        match std::fs::metadata(&db_path) {
            Ok(m) => format!("{} МБ", m.len() / (1024 * 1024)),
            Err(_) => "база ещё не создана".to_string(),
        },
        index_config.bulk_batch_threshold,
        entry.debounce_ms.unwrap_or(index_config.debounce_ms),
        entry.batch_ms.unwrap_or(index_config.batch_ms),
        quick_window_note,
        index_config.batch_size
    );

    // Работала ли база в оперативной памяти. От этого зависит, нужен ли сброс
    // на диск после индексации, и что писать в итоге. Признак «файл базы есть»
    // для этого не годится: пустышки создаёт сервер выдачи, и успеет он это
    // сделать до старта воркера или нет — зависит от порядка запуска служб
    // (на узле сети сервер стартует ПОСЛЕ демона, на рабочей станции —
    // раньше). Режим должен быть один и тот же в обоих случаях.
    let mut worked_in_memory = false;

    let mut storage = if db_has_rows {
        tracing::info!(
            "[{}] база уже существует — режим хранилища: на диске (память демона {})",
            path.display(),
            crate::logging::memory_note()
        );
        match Storage::open_file(&db_path) {
            Ok(s) => s,
            Err(e) => {
                fail_worker(&state, &path, format!("Storage::open_file: {}", e));
                return;
            }
        }
    } else {
        // Фактический режим считаем той же функцией, что и `open_auto`, —
        // для новой базы (размер 0) он определён однозначно, расхождения с
        // тем, что реально откроется, быть не может.
        // Взвешиваем папку: только по её весу и можно судить, потянет ли
        // машина работу в памяти. Размер пустого файла базы об этом молчит.
        let weigh_started = std::time::Instant::now();
        let source_bytes = crate::indexer::estimate_source_bytes(&path, &index_config);
        storage_config.expected_bytes = index_config.memory_estimate_bytes(source_bytes);

        let planned = crate::storage::memory::determine_storage_mode(&storage_config, &db_path);
        worked_in_memory = matches!(planned, crate::storage::memory::StorageMode::InMemory);
        tracing::info!(
            "[{}] новая база — режим хранилища: {} (настройка «{}»; исходники {}, \
             работа в памяти обошлась бы примерно в {} (множитель {}), свободно {}, \
             разрешено занять {} % — взвешивание заняло {} мс)",
            path.display(),
            storage_mode_ru(&planned),
            storage_config.mode,
            crate::logging::human_bytes(source_bytes),
            crate::logging::human_bytes(storage_config.expected_bytes),
            index_config.memory_estimate_factor_effective(),
            crate::logging::human_bytes(crate::storage::memory::available_ram()),
            storage_config.memory_max_percent,
            weigh_started.elapsed().as_millis()
        );
        match Storage::open_auto(&db_path, &storage_config) {
            Ok(s) => s,
            Err(e) => {
                fail_worker(&state, &path, format!("Storage::open_auto: {}", e));
                return;
            }
        }
    };

    // 5a. Применить schema_extensions процессора, соответствующего этому репо.
    //     Двухступенчатый resolve: явный `language` из daemon.toml → fallback
    //     на auto-detect по маркерам корня. DDL идемпотентен (`IF NOT EXISTS`),
    //     повторный вызов на каждом старте безопасен.
    //
    //     Без этого вызова в сборке `bsl-indexer.exe` BSL-tools падают с
    //     `no such table: metadata_objects` (см. v0.8.0 регрессия —
    //     apply_schema_extensions раньше вызывался только в CLI-команде Index).
    let resolved_processor = processor_registry
        .as_ref()
        .and_then(|reg| reg.resolve(entry.language.as_deref(), &path).cloned());
    if let Some(proc) = resolved_processor.as_ref() {
        // 5a-0. Догнать схему существующей БД (idempotent ALTER) ДО
        //       apply_schema_extensions: иначе CREATE INDEX по новой колонке
        //       рвёт DDL-батч на БД, созданной старым бинарником.
        if let Err(e) = proc.migrate_repo_index(&path, storage.conn()) {
            tracing::warn!(
                "[{}] миграция схемы процессора «{}» упала: {}",
                path.display(),
                proc.name(),
                e
            );
        }
        let exts = proc.schema_extensions();
        if !exts.is_empty() {
            if let Err(e) = storage.apply_schema_extensions(exts) {
                tracing::warn!(
                    "[{}] расширение схемы процессора «{}» упало: {}. \
                     Базовая индексация продолжится, но инструменты надстройки могут не работать.",
                    path.display(),
                    proc.name(),
                    e
                );
            } else {
                tracing::info!(
                    "[{}] схема процессора «{}» применена ({} команд)",
                    path.display(),
                    proc.name(),
                    exts.len()
                );
            }
        }
    }

    // На новой базе (и при неполной надстройке) закрываем инструменты
    // расширения с самого начала ядра: ключа `extras_build_complete` в базе ещё
    // нет, а его отсутствие читается как «готово». Без явного снятия
    // extension-tools отвечали бы пустыми данными весь проход ядра, пока
    // отметка не будет выставлена перед фазой надстройки.
    if let Some(proc) = resolved_processor.as_ref() {
        let extras_incomplete =
            !db_has_rows || !storage.extras_build_complete() || !proc.extras_present(&storage);
        if extras_incomplete {
            if let Err(e) = storage.set_extras_build_complete(false) {
                tracing::warn!(
                    "[{}] не снята отметка завершённости надстройки: {}",
                    path.display(),
                    e
                );
            }
        }
    }

    // Называем вещи своими именами: на существующей базе это НЕ первичная
    // индексация, а сверка при старте — время и размер каждого файла
    // сравниваются с записанным, переиндексируются только разошедшиеся.
    crate::logging::block_separator();
    if db_has_rows {
        tracing::info!(
            "[{}] начата проверка изменений при старте: сверяю время и размер файлов с базой",
            path.display()
        );
    } else {
        tracing::info!(
            "[{}] начата первичная индексация: базы ещё нет, читаю все файлы",
            path.display()
        );
    }
    // Полное время работы с базой считаем отсюда: пользователю нужно знать,
    // сколько папка была занята целиком, а не сколько отработало одно ядро
    // индексатора. Накопитель этапов чистим, чтобы в раскладку не попали
    // этапы прошлого прохода этого же потока.
    let whole_started = std::time::Instant::now();
    let started_at_local = crate::logging::local_hms();
    crate::logging::stages_reset();

    // 5b. Наблюдатель — ДО стартового обхода (issue #112). Раньше он
    //     создавался после объявления готовности, и правка между концом обхода
    //     и подпиской терялась до следующего перезапуска. Теперь события копятся
    //     в очереди с начала обхода, а цикл ниже применяет их после него.
    let debounce_ms = entry.debounce_ms.unwrap_or(index_config.debounce_ms);
    let quick_ms = entry
        .quick_window_ms
        .unwrap_or(index_config.quick_window_ms);
    let batch_ms = entry.batch_ms.unwrap_or(index_config.batch_ms);
    let watcher_config = WatcherConfig {
        debounce_ms,
        quick_window_ms: quick_ms,
        batch_ms,
        exclude_dirs: index_config.exclude_dirs.clone(),
        exclude_file_patterns: index_config.exclude_file_patterns.clone(),
        repo_language: index_config.repo_language.clone(),
        extra_text_extensions: index_config.extra_text_extensions.clone(),
    };
    let (watcher, rx) = match create_watcher(&path, &watcher_config) {
        Ok(pair) => pair,
        Err(e) => {
            fail_worker(&state, &path, format!("create_watcher: {}", e));
            return;
        }
    };
    // Держим watcher на стеке — при drop watcher остановится.
    let _watcher = watcher;

    // 6. Полная переиндексация (fast-path по mtime, если БД уже есть).
    //    Первичная индексация демона — полный путь (НЕ инкремент), поэтому
    //    сборщик extras BSL здесь уместен (инкрементальные обновления идут
    //    через index_extras_for_files и сборщик не задействуют).
    let parse_collector = resolved_processor
        .as_ref()
        .and_then(|proc| proc.parse_collector());
    // Обрыв между записью файлов и надстройкой лечит только её полный пересбор
    // (#159). Не прочитали отметку — считаем, что она есть.
    let incomplete_before_reindex =
        storage.bulk_in_progress() || storage.extras_stale().unwrap_or(true);
    // Непрочитанные файлы: сюда попадают пути, не прочитанные стартовым проходом,
    // и занятые файлы цикла слежения. Живёт в памяти этого потока, то есть своя у
    // каждой папки. Потерять её при перезапуске демона не страшно: по не
    // применённому файлу в базе осталось прежнее время изменения, и стартовая
    // сверка возьмёт его заново.
    let mut retries = RetryQueue::new();
    let indexer_result = {
        let mut indexer = Indexer::with_config(&mut storage, index_config.clone());
        indexer.full_reindex_with_collector_and_stop(
            &path,
            false,
            parse_collector.as_deref(),
            Some(&stop),
        )
    };
    let core_stages = crate::logging::stages_take();
    let reindex = match indexer_result {
        Ok(result) => {
            tracing::info!(
                "[{}] {}: просмотрено {} файлов за {} мс — записано {}, без изменений {}, \
                 не индексируется {}, удалено {}",
                path.display(),
                if db_has_rows {
                    "проверка изменений при старте закончена"
                } else {
                    "первичная индексация закончена"
                },
                result.files_scanned,
                result.elapsed_ms,
                result.files_indexed,
                result.files_skipped,
                result.files_not_indexable,
                result.files_deleted
            );
            note_busy_retries(
                &mut retries,
                &[],
                report_pass_errors(&path, &result),
                std::time::Instant::now(),
                &path,
            );
            result
        }
        Err(e) => {
            // Причина обязана попасть в журнал: без неё видно только «worker
            // завершился сам», а по чему именно упала индексация — неизвестно.
            fail_worker(&state, &path, format!("full_reindex: {:#}", e));
            return;
        }
    };

    if shutdown_received(&mut shutdown_rx, &stop) {
        mark_incomplete(&storage, &path);
        tracing::info!("[{}] индексация остановлена по сигналу", path.display());
        return;
    }

    // 6. Отложенный полнотекст (см. `IndexConfig::defer_fts`) — ДО надстройки.
    //    Порядок принципиален: `search_*` нуждаются только в FTS ядра, а не в
    //    metadata/графе, и собираются раньше на время полного пересбора
    //    надстройки (десятки минут на больших конфигурациях). Соединение всё
    //    равно одно — фазы сериализуются, но поиск открывается раньше.
    //    На время сборки папка уже Ready для остальных инструментов, `search_*`
    //    закрыты флагом `fts_build_pending`. Для базы в памяти раннее Ready
    //    бессмысленно (на диске её ещё нет), но собрать FTS нужно ДО
    //    flush_to_disk — позже он в снимок не попадёт.
    //    Есть непрочитанные файлы — раньше времени не открываем: сборка недолгая, а
    //    папка всё равно должна их подождать (issue #195).
    if storage.fts_build_pending() {
        if !worked_in_memory && !stop.load(Ordering::Acquire) && retries.is_empty() {
            tokio_block_on(async {
                state.set_status(&path, PathStatus::Ready).await;
            });
            tracing::info!(
                "[{}] папка объявлена доступной — полнотекстовый поиск досчитывается; \
                 инструменты search_* включатся по её завершении, остальные уже работают",
                path.display()
            );
        }
        build_deferred_fts(&storage, &path);
    }

    // 6a. index_extras процессора — для BSL это парсинг Configuration.xml /
    //     Forms / EventSubscriptions и заполнение metadata_*-таблиц.
    //
    //     ВАЖНО: вызывается ДО flush_to_disk. Если БД была новой и открыта
    //     in-memory — записи extras должны попасть в snapshot до сброса на
    //     диск, иначе исчезнут при reopen. Для disk-режима порядок не важен,
    //     но единый код проще.
    //
    //     Ошибка не фатальна: базовая индексация уже сохранена. Логируем и
    //     продолжаем — например, для репо без Configuration.xml (старая
    //     выгрузка обработок) парсер может ничего не найти и это нормально.
    // Сколько заняла надстройка целиком — для раскладки в итоге. Ноль
    // означает, что её не пересобирали (данные не менялись).
    let mut extras_ms: u128 = 0;
    // Надстройка пересобрана полностью и успешно. При пропуске пересбора и на
    // точечном пути признак остаётся истинным, но там и `full_rebuild` ложен —
    // проверять их по отдельности не нужно.
    let mut extras_full_ok = true;
    if let Some(proc) = resolved_processor.as_ref() {
        // Гейт против холостого re-enrichment на старте: если БД уже была и
        // mtime-fast-path не нашёл изменений (0 записано / 0 удалено), а extras
        // процессора уже наполнены — полный index_extras пропускаем (он дорогой:
        // перестроение metadata_*/terms/графа на больших конфигурациях занимает
        // минуты). Любое изменение данных, новая БД или пустые extras → полный
        // проход как раньше. Инкрементальные правки покрывает watcher-цикл через
        // index_extras_for_files.
        let side_files = if db_has_rows && !incomplete_before_reindex {
            proc.changed_side_files(&path, &storage)
        } else {
            Vec::new()
        };
        let skip_extras = !incomplete_before_reindex
            && db_has_rows
            && side_files.is_empty()
            && reindex.files_indexed == 0
            && reindex.files_deleted == 0
            && storage.extras_build_complete()
            && proc.extras_present(&storage);

        // Между «ничего не менялось» и «полный пересбор» есть третий случай:
        // изменилась горстка файлов, и их пути известны. Тогда зовём тот же
        // точечный путь, которым идёт watcher-цикл, — полный пересбор на
        // больших конфигурациях стоит минуты недоступности (замер: 6 файлов из
        // 94 650 → 15,7 минуты), точечный отрабатывает за секунды. Полный
        // остаётся для новой БД, пустой надстройки и переполнения списка путей.
        let incremental_extras = !incomplete_before_reindex
            && !skip_extras
            && db_has_rows
            && !reindex.paths_overflow
            && storage.extras_build_complete()
            && proc.extras_present(&storage);

        let mut need_full = !skip_extras;
        if skip_extras {
            tracing::info!(
                "[{}] надстройка не пересобирается: данные не менялись (быстрая проверка по времени файлов), \
                 надстройка процессора «{}» уже на месте",
                path.display(), proc.name()
            );
        } else if incremental_extras {
            let changed: Vec<PathBuf> = reindex
                .changed_paths
                .iter()
                .map(|p| path.join(p))
                .chain(side_files)
                .collect();
            let deleted: Vec<PathBuf> =
                reindex.deleted_paths.iter().map(|p| path.join(p)).collect();
            let t0 = std::time::Instant::now();
            let incremental_outcome =
                proc.index_extras_for_files(&path, &mut storage, &changed, &deleted);
            extras_ms = t0.elapsed().as_millis();
            match incremental_outcome {
                Ok(()) => {
                    need_full = false;
                    tracing::info!(
                        "[{}] надстройка процессора «{}» обновлена точечно на старте за {} мс \
                         (изменено {}, удалено {})",
                        path.display(),
                        proc.name(),
                        t0.elapsed().as_millis(),
                        changed.len(),
                        deleted.len()
                    );
                }
                Err(e) => {
                    // Точечный путь оставляет надстройку в неизвестном состоянии,
                    // поэтому падение лечится полным пересбором, а не пропуском.
                    tracing::warn!(
                        "[{}] точечное обновление надстройки процессора «{}» на старте упало: {}. \
                         Переходим на полный пересбор.",
                        path.display(),
                        proc.name(),
                        e
                    );
                }
            }
        }

        if !need_full {
            if let Err(e) = storage.clear_extras_stale() {
                tracing::warn!("[{}] {:#}", path.display(), e);
            }
        }

        // Прогрессивная готовность: полный пересбор надстройки идёт минутами,
        // а базовое ядро уже записано в готовую базу. Если база на диске —
        // объявляем папку Ready сейчас: инструменты ядра начинают отвечать
        // сразу, а tools расширения отдают структурированное «слой ещё
        // строится», пока не выставлен флаг завершённости надстройки.
        // Для базы в памяти это не делаем: на диске её ещё нет, читать серверу
        // выдачи нечего.
        if need_full && !worked_in_memory && !stop.load(Ordering::Acquire) {
            if let Err(e) = storage.set_extras_build_complete(false) {
                tracing::warn!(
                    "[{}] не снята отметка завершённости надстройки: {}",
                    path.display(),
                    e
                );
            }
            // Процессор без своих таблиц надстройку не строит, «пересбор» у него
            // мгновенный. Открывать ради него папку, которая ждёт непрочитанные
            // файлы, незачем (issue #195).
            if retries.is_empty() || !proc.schema_extensions().is_empty() {
                announce_early(&state, &path, &mut retries);
                tracing::info!(
                    "[{}] базовая индексация готова — папка объявлена доступной; \
                     надстройка процессора «{}» досчитывается в фоне, \
                     инструменты расширения включатся по её завершении",
                    path.display(),
                    proc.name()
                );
            }
        }

        if need_full && !stop.load(Ordering::Acquire) {
            let t0 = std::time::Instant::now();
            // Сообщаем о НАЧАЛЕ: на больших конфигурациях полный пересбор идёт
            // минутами, и если он встанет — в журнале должна остаться запись
            // о том, на чём именно встали, а не тишина после прошлой строки.
            tracing::info!(
                "[{}] начат полный пересбор надстройки процессора «{}» \
                 (на больших конфигурациях занимает минуты)",
                path.display(),
                proc.name()
            );
            let full_outcome = proc
                .index_extras(&path, &mut storage)
                .and_then(|()| storage.clear_extras_stale());
            extras_ms = t0.elapsed().as_millis();
            if let Err(e) = full_outcome {
                extras_full_ok = false;
                tracing::warn!(
                    "[{}] полный пересбор надстройки процессора «{}» упал: {}. \
                     Базовая индексация при этом сохранена.",
                    path.display(),
                    proc.name(),
                    e
                );
            } else {
                tracing::info!(
                    "[{}] полный пересбор надстройки процессора «{}» выполнен за {} мс",
                    path.display(),
                    proc.name(),
                    extras_ms
                );
            }
            // Отметку снял этот проход — он её и возвращает: процессор без своей
            // надстройки (`StandardLanguageProcessor`) сам этого не делает. После
            // падения тоже: иначе инструменты расширения закрыты навсегда, а
            // данные — ровно те, что есть. Ближайший полный проход (или рестарт
            // демона) повторит сборку.
            if let Err(e) = storage.set_extras_build_complete(true) {
                tracing::warn!(
                    "[{}] не выставлена отметка завершённости надстройки: {}",
                    path.display(),
                    e
                );
            }
        }
    }

    // 6b. Номер версии данных — только если проход разобрал КАЖДЫЙ файл
    //     (`--force` или пустая база) и надстройка пересобрана полностью и
    //     успешно. Строго ДО flush_to_disk: в in-memory режиме запись после
    //     сброса осталась бы только в памяти. Провал записи не фатален — базовая
    //     индексация уже сохранена, а расхождение видно по отсутствию номера.
    if reindex.full_rebuild && extras_full_ok {
        if let Err(e) = storage.set_data_version(Storage::INDEX_DATA_VERSION) {
            tracing::warn!(
                "[{}] не удалось записать номер версии данных: {}. \
                 Базовая индексация при этом сохранена.",
                path.display(),
                e
            );
        }
    }

    if shutdown_received(&mut shutdown_rx, &stop) {
        mark_incomplete(&storage, &path);
        tracing::info!("[{}] индексация остановлена по сигналу", path.display());
        return;
    }

    // 7. Если БД была новой и открылась в памяти — flush + reopen в disk.
    //    Если уже был disk — ничего делать не нужно, изменения уже на диске.
    let extras_stages = crate::logging::stages_take();
    let flush_started = std::time::Instant::now();
    let mut stopped = false;
    if worked_in_memory {
        let retry = |error: &anyhow::Error| {
            let reason = format!("Сброс базы из памяти на диск, идут повторы: {:#}", error);
            tracing::warn!("[{}] {}", path.display(), reason);
            tokio_block_on(async { state.set_error(&path, reason).await });
            let next = std::time::Instant::now() + FLUSH_RETRY;
            while std::time::Instant::now() < next {
                if shutdown_received(&mut shutdown_rx, &stop) {
                    stopped = true;
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            flush_started.elapsed() < FLUSH_RETRY_FOR
        };
        let moved = move_to_disk(storage, &db_path, retry);
        if stopped {
            tracing::info!("[{}] индексация остановлена по сигналу", path.display());
            return;
        }
        storage = match moved {
            Ok(s) => s,
            Err(e) => {
                fail_worker(
                    &state,
                    &path,
                    format!("Сброс базы из памяти на диск: {:#}", e),
                );
                return;
            }
        };
        tracing::info!("[{}] база переоткрыта на диске", path.display());

        // База в памяти закрыта — просим распределитель вернуть её системе.
        // Без этого освобождённое остаётся в куче процесса, следующая папка
        // видит память как занятую и уходит на диск, хотя машина потянула бы.
        // Печатаем «было/стало»: решение о режиме принимается по свободной
        // памяти, и по журналу должно быть видно, вернулась она или нет.
        let before = crate::logging::process_memory_bytes();
        let released = crate::storage::memory::release_free_memory();
        let after = crate::logging::process_memory_bytes();
        match (before, after) {
            (Some(b), Some(a)) => tracing::info!(
                "[{}] память после работы в памяти: было {}, стало {} (возврат системе: {})",
                path.display(),
                crate::logging::human_bytes(b),
                crate::logging::human_bytes(a),
                if released {
                    "выполнен"
                } else {
                    "система такого не умеет"
                }
            ),
            _ => tracing::info!(
                "[{}] возврат памяти системе: {}",
                path.display(),
                if released {
                    "выполнен"
                } else {
                    "система такого не умеет"
                }
            ),
        }
    }

    // Initial reindex мог накопить много страниц в WAL (особенно для больших
    // репо с 90k+ файлов). `PRAGMA wal_autocheckpoint=500` не гарантирует
    // физическое уменьшение файла — нужен явный TRUNCATE.
    match storage.checkpoint_truncate() {
        Ok((0, log_pages, _)) => {
            tracing::info!(
                "[{}] журнал WAL схлопнут: вытеснено страниц {}",
                path.display(),
                log_pages
            );
        }
        Ok((busy, _, _)) => {
            tracing::info!(
                "[{}] журнал WAL схлопнут частично (занято читателями: {})",
                path.display(),
                busy
            );
        }
        Err(e) => {
            tracing::warn!(
                "[{}] схлопывание журнала WAL после первичной индексации не удалось: {}",
                path.display(),
                e
            );
        }
    }

    // Итог по папке — то, что первым делом ищут в присланном журнале.
    // Первым числом идёт ПОЛНОЕ время работы с базой: ядро индексатора,
    // надстройка процессора и сброс на диск вместе. Прежде здесь стояло время
    // одного ядра, и на больших конфигурациях оно занижало правду в разы —
    // надстройка растёт быстрее ядра.
    let flush_ms = flush_started.elapsed().as_millis();
    let whole_ms = whole_started.elapsed().as_millis();
    let others_ms = whole_ms.saturating_sub(reindex.elapsed_ms as u128 + extras_ms + flush_ms);
    let mut parts = vec![format!(
        "ядро {}",
        crate::logging::human_ms(reindex.elapsed_ms as u128)
    )];
    if extras_ms > 0 {
        parts.push(format!(
            "надстройка {}",
            crate::logging::human_ms(extras_ms)
        ));
    }
    parts.push(format!(
        "сброс на диск {}",
        crate::logging::human_ms(flush_ms)
    ));
    // «Прочее» — освобождение памяти под разобранные файлы и переходы между
    // шагами. Показываем, только когда оно заметно, иначе слагаемые не сходятся
    // с полным временем и в это упирается первый же читатель журнала.
    if others_ms >= 1000 {
        parts.push(format!("прочее {}", crate::logging::human_ms(others_ms)));
    }

    // Короткая сводка: что за папка, когда начали, что делали по этапам, когда
    // закончили. Печатается при любой настройке подробности — метка «итог»
    // пропускается фильтром всегда.
    let mut stages = core_stages;
    stages.extend(extras_stages);
    tracing::info!(
        target: crate::logging::SUMMARY_TARGET,
        "[{}] {}, начало {}",
        path.display(),
        if db_has_rows { "проверка изменений при старте" } else { "первичная индексация" },
        started_at_local
    );
    for line in crate::logging::stages_block(&stages) {
        tracing::info!(target: crate::logging::SUMMARY_TARGET, "[{}] {}", path.display(), line);
    }
    tracing::info!(
        target: crate::logging::SUMMARY_TARGET,
        "[{}] конец, обработано {} файлов за {} ({}), режим хранилища {}, память демона {}",
        path.display(),
        reindex.files_scanned,
        crate::logging::human_ms(whole_ms),
        parts.join(", "),
        if worked_in_memory {
            "в оперативной памяти со сбросом на диск"
        } else {
            "на диске"
        },
        crate::logging::memory_note()
    );

    // 9. Отпустить permit — следующий worker может начинать initial reindex.
    drop(_permit);

    // 10. Перевести в Ready и запустить watcher. Пока ждём непрочитанные файлы —
    //     `error`, снимет его цикл слежения.
    crate::logging::stage_idle();
    let outcome = batch_outcome(true, 0, waiting_files(&retries), 0, true);
    let unread = unread_files(&retries, &path);
    tokio_block_on(async {
        state.set_unread_files(&path, unread).await;
        match outcome {
            Ok(()) => state.set_status(&path, PathStatus::Ready).await,
            Err(msg) => state.set_error(&path, msg).await,
        }
    });

    // 8. Watcher-цикл. Наблюдатель создан до стартового обхода (шаг 6):
    //    события, пришедшие во время обхода и после него, уже лежат в очереди
    //    и будут применены первыми пачками.

    // Пока дополнительный индекс не готов, serve продолжает обычный grep_code.
    // Наблюдатель уже собирает события и применит их после построения.
    let trigram_started = std::time::Instant::now();
    let trigram_was_enabled = storage.code_trigrams_enabled();
    match storage.configure_code_trigrams(index_config.grep_code_trigram, &stop) {
        Ok(Some(files)) => tracing::info!(
            "[{}] индекс триграмм grep_code: обработано {} файлов за {} мс",
            path.display(),
            files,
            trigram_started.elapsed().as_millis()
        ),
        Ok(None) => {}
        Err(error) => tracing::warn!(
            "[{}] не удалось настроить индекс триграмм grep_code: {:#}",
            path.display(),
            error
        ),
    }
    if trigram_was_enabled != storage.code_trigrams_enabled() {
        if let Some(cache_client) = &cache_client {
            let repo = entry.effective_alias();
            tokio_block_on(async {
                cache_client.invalidate_repo(&repo).await;
            });
        }
    }

    // Окно одиночной правки для строки журнала: при нуле режим выключен.
    let quick_note = if quick_ms == 0 {
        "одиночный режим выключен".to_string()
    } else {
        format!("окно одиночной правки {} мс", quick_ms)
    };
    tracing::info!(
        "[{}] слежение за файлами включено до стартовой сверки (пауза после события {} мс, \
         окно пакета {} мс, {}); события, пришедшие во время сверки, применяются следующими пачками",
        path.display(),
        debounce_ms,
        batch_ms,
        quick_note
    );

    let registry = ParserRegistry::from_languages(&index_config.languages);
    // Эффективный лимит для file_contents — пробросим в apply_event,
    // чтобы Indexer::with_config не пересоздавался на каждое событие.
    let max_code_file_size = index_config.max_code_file_size_bytes;
    let repo_language = index_config.repo_language.clone();
    let extra_text_extensions = index_config.extra_text_extensions.clone();

    // Основной цикл обработки батчей. Idle-таймаут 500 мс даёт шанс проверить
    // shutdown-сигнал даже если файлов давно не меняли.
    const IDLE_POLL_MS: u64 = 500;
    // Обвязка для обработки пакетов — собирается один раз на весь цикл.
    // Отметка о предупреждении по WAL живёт здесь же: она одна на поток папки.
    let wal_warned_at = std::cell::Cell::new(None);
    let ctx = BatchContext {
        path: &path,
        entry: &entry,
        state: &state,
        registry: &registry,
        max_code_file_size,
        repo_language: repo_language.as_deref(),
        extra_text_extensions: &extra_text_extensions,
        resolved_processor: resolved_processor.as_ref(),
        cache_client: cache_client.as_ref(),
        index_config: &index_config,
        wal_warned_at: &wal_warned_at,
        stop: &stop,
    };

    loop {
        if shutdown_received(&mut shutdown_rx, &stop) {
            break;
        }

        let collected = match poll_batch(&rx, IDLE_POLL_MS, quick_ms, debounce_ms, batch_ms) {
            // Удаления путей, неизвестных индексу (журнал SQLite соседнего
            // процесса и т. п.), отсеиваются до строки журнала: наблюдатель
            // пропускает любой исчезнувший путь (issue #116).
            Ok(Some(mut b)) => {
                b.events.retain(|event| {
                    !is_noop_deletion(&storage, &path, event)
                        || retries.keys().any(|p| p.starts_with(event_path(event)))
                        || resolved_processor
                            .as_ref()
                            .is_some_and(|p| p.reads_unindexed_file(event_path(event)))
                });
                if b.events.is_empty() {
                    Vec::new()
                } else {
                    // Число изменившихся файлов точное только когда сбор закончился
                    // тишиной. Упёрлись в потолок — поток ещё идёт, и в очереди
                    // осталось; говорим об этом прямо, иначе число в журнале
                    // прочтут как итог.
                    // Черта — здесь: сбор изменений уже начало новой работы, и
                    // отделять надо от предыдущей операции, а не от собственной
                    // первой строки.
                    crate::logging::block_separator();
                    if b.settled {
                        tracing::info!(
                            "[{}] наблюдатель собрал изменения: {} (поток событий утих, \
                         это все изменения)",
                            path.display(),
                            crate::logging::plural(
                                b.events.len() as u64,
                                "файл",
                                "файла",
                                "файлов"
                            )
                        );
                    } else {
                        tracing::info!(
                        "[{}] наблюдатель собрал изменения: {} — поток событий не утих за {} мс, \
                         остальные попадут в следующую пачку",
                        path.display(),
                        crate::logging::plural(b.events.len() as u64, "файл", "файла", "файлов"),
                        batch_ms
                    );
                    }
                    b.events
                }
            }
            // Тишина в папке. Это ещё не повод идти на новый круг: мог подойти
            // срок повтора по занятому файлу, а своего события по нему больше
            // не будет — выгрузка закончилась, менять уже нечего.
            Ok(None) => Vec::new(),
            Err(_) => break, // канал закрыт — watcher дропнут
        };

        // `.code-index` удалили под работающим демоном: соединение писало бы в
        // уже удалённый файл, а папка оставалась бы `ready` (#214). Воркер
        // завершается, сторож запускает его снова, и папка строится с нуля.
        if storage.file_lost(&db_path) {
            fail_worker(
                &state,
                &path,
                "файл базы удалён или подменён, индекс строится заново".to_string(),
            );
            return;
        }

        let from_watcher = collected.len();
        let now = std::time::Instant::now();
        postpone_unreadable(&mut retries, now);
        let (batch, retried) = with_due_retries(collected, &retries, now);
        if batch.is_empty() {
            continue;
        }
        if retried > 0 {
            let files = crate::logging::plural(retried as u64, "файл", "файла", "файлов");
            if from_watcher == 0 {
                // Своей строки о сборе изменений у такой пачки нет — черту
                // ставим сами, иначе её сводка приклеится к прошлой работе.
                crate::logging::block_separator();
                tracing::info!(
                    "[{}] повторная попытка по файлам, которые были заняты: {}",
                    path.display(),
                    files
                );
            } else {
                tracing::info!(
                    "[{}] к пачке добавлено на повторную попытку: {}",
                    path.display(),
                    files
                );
            }
        }

        match process_batch(&ctx, &mut storage, &batch, &mut retries) {
            BatchStep::Continue => {}
            BatchStep::Stop => break,
        }
    }

    tracing::info!(
        "[{}] остановка worker'а, завершающее схлопывание журнала WAL",
        path.display()
    );
    if let Err(e) = storage.checkpoint_truncate() {
        tracing::warn!(
            "[{}] завершающее схлопывание журнала WAL не удалось: {}",
            path.display(),
            e
        );
    }
}

/// Семафор слотов initial reindex закрыт — демон останавливается.
#[derive(Debug)]
struct SlotClosed;

/// Взять слот initial reindex. Вынесено отдельной функцией ради модульного
/// теста — тем же приёмом, что `batch_outcome` и `allow_respawn`.
///
/// * `Ok(None)` — ограничение не задано, слот не нужен;
/// * `Ok(Some(permit))` — слот получен, держится на всё время initial reindex;
/// * `Err(SlotClosed)` — семафор закрыт, воркеру надо тихо завершиться.
///
/// Закрытие семафора бывает только при остановке демона, поэтому это штатный
/// исход, а не нарушенный инвариант: паника на нём давала лишний перезапуск
/// воркера сторожем и запись в журнале, маскирующую настоящие аварии.
async fn acquire_initial_slot(
    limiter: Option<Arc<Semaphore>>,
    stop: Arc<AtomicBool>,
) -> Result<Option<OwnedSemaphorePermit>, SlotClosed> {
    let Some(sem) = limiter else {
        return if stop.load(Ordering::Acquire) {
            Err(SlotClosed)
        } else {
            Ok(None)
        };
    };
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(SlotClosed);
        }
        match tokio::time::timeout(
            std::time::Duration::from_millis(100),
            sem.clone().acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => return Ok(Some(permit)),
            Ok(Err(_)) => return Err(SlotClosed),
            Err(_) => {}
        }
    }
}

/// Решение о статусе папки по итогам батча. Вынесено чистой функцией ради
/// модульного теста: «готово» допустимо ТОЛЬКО когда прошли все три шага —
/// применение каждого события, фиксация транзакции и пересборка extras.
///
/// Провал любого из них означает неполный или рассогласованный срез. Ready на
/// нём был бы ложным «готово»: сервер выдачи начал бы отдавать устаревшее как
/// актуальное, и признака этого в ответе нет.
///
/// `failed` — события, которые применить не удалось, `waiting` — непрочитанные
/// файлы, которых папка ещё ждёт, по всей очереди повторов.
///
/// `Ok(())` — можно выставлять Ready. `Err(текст)` — причина, по которой папка
/// помечается сбойной; текст уходит в поле `error` состояния демона.
fn batch_outcome(
    commit_ok: bool,
    failed: usize,
    waiting: usize,
    batch_len: usize,
    extras_ok: bool,
) -> Result<(), String> {
    if !commit_ok {
        return Err(
            "фиксация батча не удалась — данные не применены, см. журнал демона".to_string(),
        );
    }
    if failed > 0 {
        return Err(format!(
            "батч применён частично: {} из {} событий не удалось — эти файлы \
             остались в индексе прежней версии, см. журнал демона",
            failed, batch_len
        ));
    }
    if waiting > 0 {
        return Err(format!(
            "не прочитано файлов: {} — заняты другим процессом, закрыты правами или \
             не записаны в базу, в индексе их прежняя версия. Идут повторы; через две-три минуты папка \
             ответит и без этих файлов, их список — в get_stats, поле unread_files",
            waiting
        ));
    }
    if !extras_ok {
        return Err(
            "базовый индекс обновлён, но слой extras не пересобран — граф вызовов \
             и связи данных отстают, см. журнал демона"
                .to_string(),
        );
    }
    Ok(())
}

/// С какого числа страниц журнала WAL схлопывание считается застрявшим. Порог
/// около 16 МБ при странице 4 КБ: меньше — обычная короткая помеха от чужого
/// чтения, она разойдётся сама, и предупреждать о ней незачем.
const WAL_STUCK_WARN_FRAMES: i64 = 4096;

/// Как часто повторять предупреждение, пока чужое чтение не отпустит журнал.
/// Десять минут: чаще — значит засорять журнал демона одной и той же строкой,
/// реже — легко пропустить затянувшуюся беду.
const WAL_STUCK_WARN_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// Пора ли предупредить о не схлопнутом журнале WAL.
///
/// Вынесено чистой функцией ради модульного теста — тем же приёмом, что
/// `batch_outcome`.
fn wal_warning_due(
    busy: i64,
    log_frames: i64,
    last: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    if busy == 0 || log_frames < WAL_STUCK_WARN_FRAMES {
        return false;
    }
    match last {
        None => true,
        Some(t) => now.saturating_duration_since(t) >= WAL_STUCK_WARN_EVERY,
    }
}

/// Запомнить имя не применённого файла для сводки по пакету — но не больше
/// `STUCK_NAMES_IN_SUMMARY` штук.
fn remember_stuck(names: &mut Vec<String>, root: &PathBuf, event: &FileEvent, why: &str) {
    if names.len() >= STUCK_NAMES_IN_SUMMARY {
        return;
    }
    let abs = event_path(event);
    let rel = abs
        .strip_prefix(root)
        .unwrap_or(abs)
        .to_string_lossy()
        .replace('\\', "/");
    names.push(format!("{} ({})", rel, why));
}

/// Добавить к пачке от наблюдателя отложенные повторы, чей срок подошёл.
/// Возвращает пачку и число добавленного.
///
/// Файлы, по которым событие пришло своим ходом, повторно не добавляем: они и
/// так будут применены в этой пачке, а запись о повторе снимет
/// `note_busy_retries` по её итогам.
fn with_due_retries(
    mut batch: Vec<FileEvent>,
    retries: &RetryQueue,
    now: std::time::Instant,
) -> (Vec<FileEvent>, usize) {
    let in_batch: std::collections::HashSet<PathBuf> =
        batch.iter().map(|e| event_path(e).clone()).collect();
    let due: Vec<FileEvent> = retries
        .values()
        .filter(|r| r.due <= now && !in_batch.contains(event_path(&r.event)))
        .map(|r| r.event.clone())
        .collect();
    let added = due.len();
    batch.extend(due);
    (batch, added)
}

/// Сводка ошибок полного прохода в журнал и события на повтор по путям, которые
/// прочитать не удалось. Раньше ошибки старта и пакетного прохода не попадали
/// в журнал демона вовсе (issue #130).
fn report_pass_errors(root: &Path, result: &crate::indexer::IndexResult) -> Vec<FileEvent> {
    if !result.errors.is_empty() {
        let names: Vec<String> = result
            .errors
            .iter()
            .take(STUCK_NAMES_IN_SUMMARY)
            .map(|(p, e)| format!("{} ({})", if p.is_empty() { "." } else { p }, e))
            .collect();
        tracing::warn!(
            "[{}] проход завершён с ошибками чтения: {}; первые: {}. Записи этих путей \
             сохранены, повтор — по расписанию для занятых файлов",
            root.display(),
            result.errors.len(),
            names.join("; ")
        );
    }
    let mut seen = std::collections::HashSet::new();
    result
        .unreadable_paths
        .iter()
        .filter(|rel| seen.insert(rel.as_str()))
        .map(|rel| {
            if rel.is_empty() {
                FileEvent::Modified(root.to_path_buf())
            } else {
                FileEvent::Modified(root.join(rel))
            }
        })
        .collect()
}

/// Обновить очередь повторов по итогам пачки.
///
/// Файл, который снова оказался занят, получает +1 к счётчику попыток и новый
/// срок. Исчерпав частые повторы, он остаётся в очереди на редкие, а папка его
/// больше не ждёт. Всё остальное из пачки из очереди снимается вместе с
/// вложенными путями: событие либо применено, либо провалилось насовсем —
/// повторять нечего.
fn note_busy_retries(
    retries: &mut RetryQueue,
    batch: &[FileEvent],
    busy: Vec<FileEvent>,
    now: std::time::Instant,
    root: &Path,
) {
    let busy_paths: std::collections::HashSet<PathBuf> =
        busy.iter().map(|e| event_path(e).clone()).collect();
    for event in batch {
        let p = event_path(event);
        if !retries.is_empty() && !busy_paths.contains(p) {
            retries.retain(|queued, _| busy_paths.contains(queued) || !queued.starts_with(p));
        }
    }
    for event in busy {
        let p = event_path(&event).clone();
        let (attempts, released) = match retries.get(&p) {
            // Файл, который папка уже не ждёт, снова изменили: частые повторы
            // начинаются заново, но папка остаётся открытой — иначе постоянно
            // занятый журнал держал бы её в `error`.
            Some(r) if r.released && r.due > now => (1, true),
            Some(r) => (r.attempts + 1, r.released),
            None => (1, false),
        };
        let delay = BUSY_RETRY_DELAYS_SEC
            .get(attempts - 1)
            .map(|&sec| std::time::Duration::from_secs(sec));
        if delay.is_none() && !released {
            tracing::warn!(
                "[{}] файл {} не прочитан после {} попыток: занят другим процессом, закрыт \
                 правами или не записан в базу. В индексе осталась прежняя версия, папка отвечает без него; повтор — \
                 раз в {} мин",
                root.display(),
                p.display(),
                attempts,
                UNREAD_RETRY_EVERY.as_secs() / 60
            );
        }
        retries.insert(
            p,
            BusyRetry {
                event,
                attempts,
                due: now + delay.unwrap_or(UNREAD_RETRY_EVERY),
                released: released || delay.is_none(),
            },
        );
    }
}

/// Сколько непрочитанных файлов папка ещё ждёт. Не ноль — она не готова.
fn waiting_files(queue: &RetryQueue) -> usize {
    queue.values().filter(|r| !r.released).count()
}

/// Непрочитанные файлы для состояния демона: и те, которых папка ждёт, и те,
/// без которых она отвечает.
fn unread_files(queue: &RetryQueue, root: &Path) -> Option<UnreadFiles> {
    if queue.is_empty() {
        return None;
    }
    let mut paths: Vec<String> = queue
        .keys()
        .map(|p| {
            let rel = p.strip_prefix(root).unwrap_or(p).to_string_lossy();
            if rel.is_empty() {
                ".".to_string()
            } else {
                rel.replace('\\', "/")
            }
        })
        .collect();
    paths.sort();
    paths.truncate(UNREAD_NAMES_MAX);
    Some(UnreadFiles {
        count: queue.len(),
        paths,
    })
}

/// Открыть папку на время полного пересбора надстройки: он идёт минутами.
/// Непрочитанные файлы сразу попадают в список, и папка их не ждёт: закрывать её
/// снова после пересбора было бы хуже.
fn announce_early(state: &DaemonState, path: &Path, queue: &mut RetryQueue) {
    for retry in queue.values_mut() {
        retry.released = true;
    }
    let unread = unread_files(queue, path);
    tokio_block_on(async {
        state.set_unread_files(path, unread).await;
        state.set_status(path, PathStatus::Ready).await;
    });
}

/// Отодвинуть редкий повтор, если файл по-прежнему не открывается: ради пробы
/// незачем выводить папку из `ready` и трогать надстройку.
fn postpone_unreadable(queue: &mut RetryQueue, now: std::time::Instant) {
    for retry in queue.values_mut() {
        if retry.due > now || retry.attempts <= BUSY_RETRY_DELAYS_SEC.len() {
            continue;
        }
        let path = event_path(&retry.event);
        let probe = if path.is_dir() {
            std::fs::read_dir(path).map(drop)
        } else {
            std::fs::File::open(path).map(drop)
        };
        if probe.is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound) {
            retry.due = now + UNREAD_RETRY_EVERY;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_removes_module_and_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut storage = Storage::open_in_memory().unwrap();
        let registry = ParserRegistry::new_all();
        let ctx = ApplyContext {
            root: &root,
            registry: &registry,
            max_code_file_size: 102400,
            max_file_size: 102400,
            repo_language: Some("bsl"),
            extra_text_extensions: &[],
            exclude_dirs: &[],
        };
        let dir = root.join("CommonModules/Gamma");
        std::fs::create_dir_all(dir.join("Ext")).unwrap();
        let file = dir.join("Ext/Module.bsl");
        let control = root.join("Control.bsl");
        std::fs::write(&control, "Procedure Stay() Export\nEndProcedure").unwrap();
        apply_event(&mut storage, &FileEvent::Created(control), &ctx);
        for directory in [false, true] {
            std::fs::write(
                &file,
                "Procedure CallDirect() Export\n Alpha.Run();\nEndProcedure",
            )
            .unwrap();
            apply_event(&mut storage, &FileEvent::Created(file.clone()), &ctx);
            let path = "CommonModules/Gamma/Ext/Module.bsl";
            assert!(storage.get_file_by_path(path).unwrap().is_some());
            assert_eq!(storage.get_callees("CallDirect", None).unwrap().len(), 1);
            let (_watcher, rx) = create_watcher(&root, &WatcherConfig::default()).unwrap();
            if directory {
                std::fs::rename(&dir, tmp.path().join("Moved")).unwrap();
            } else {
                std::fs::remove_file(&file).unwrap();
            }
            let batch = poll_batch(&rx, 3000, 0, 200, 1000).unwrap().unwrap();
            storage.begin_batch().unwrap();
            for ev in &batch.events {
                apply_event(&mut storage, ev, &ctx);
            }
            storage.commit_batch().unwrap();
            assert!(
                storage.get_file_by_path(path).unwrap().is_none(),
                "{:?}",
                batch.events
            );
            assert!(storage
                .get_callees_filtered("CallDirect", None, Some(path))
                .unwrap()
                .is_empty());
            assert!(storage.get_file_by_path("Control.bsl").unwrap().is_some());
        }
    }

    /// Исчезнувший каталог с точкой в имени убирает свои файлы, а удаление
    /// неизвестного индексу пути (журнал SQLite соседнего процесса) пачку не
    /// будит (issues #116, #112).
    #[test]
    fn исчезнувший_каталог_с_точкой_и_шумные_удаления() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut storage = Storage::open_in_memory().unwrap();
        let registry = ParserRegistry::new_all();
        let ctx = ApplyContext {
            root: &root,
            registry: &registry,
            max_code_file_size: 102400,
            max_file_size: 102400,
            repo_language: Some("bsl"),
            extra_text_extensions: &[],
            exclude_dirs: &[],
        };
        let dir = root.join("Обработка.v2");
        std::fs::create_dir_all(dir.join("Ext")).unwrap();
        let file = dir.join("Ext/Module.bsl");
        std::fs::write(&file, "Procedure Run() Export\nEndProcedure").unwrap();
        apply_event(&mut storage, &FileEvent::Created(dir.clone()), &ctx);
        let key = "Обработка.v2/Ext/Module.bsl";
        assert!(storage.get_file_by_path(key).unwrap().is_some());

        let noise = FileEvent::Deleted(root.join("queue.db-journal"));
        assert!(is_noop_deletion(&storage, &root, &noise));
        for event in [
            FileEvent::Deleted(dir.clone()),
            FileEvent::Deleted(file.clone()),
            FileEvent::Modified(root.join("queue.db-journal")),
            FileEvent::Rescan(root.clone(), "тест".into()),
        ] {
            assert!(!is_noop_deletion(&storage, &root, &event), "{event:?}");
        }

        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            apply_event(&mut storage, &FileEvent::Deleted(dir.clone()), &ctx),
            ApplyOutcome::Applied
        );
        assert!(storage.get_file_by_path(key).unwrap().is_none());
        assert!(is_noop_deletion(&storage, &root, &FileEvent::Deleted(dir)));
    }

    /// Папку переименовали, в новой удалили файл, а под старым именем создали
    /// другую папку с таким же файлом: удаление приходит со старым путём и не
    /// должно выбросить из индекса новый файл.
    #[test]
    fn запоздалое_удаление_не_убирает_живой_файл() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dir = root.join("pkg");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("main.py");
        std::fs::write(&file, "def old_folder():\n    return 1\n").unwrap();
        let gone = dir.join("gone.py");
        std::fs::write(&gone, "def removed():\n    return 1\n").unwrap();
        let mut storage = Storage::open_in_memory().unwrap();
        Indexer::with_config(&mut storage, IndexConfig::default())
            .full_reindex(&root, true)
            .unwrap();
        std::fs::write(&file, "def new_folder():\n    return 2\n").unwrap();
        std::fs::remove_file(&gone).unwrap();

        let entry = crate::daemon_core::config::parse_str(&format!(
            "[[paths]]\npath = '{}'\n",
            root.display()
        ))
        .unwrap()
        .paths
        .remove(0);
        let state = DaemonState::new();
        let registry = ParserRegistry::new_all();
        let index_config = IndexConfig::default();
        let wal_warned_at = std::cell::Cell::new(None);
        let stop = AtomicBool::new(false);
        let ctx = BatchContext {
            path: &root,
            entry: &entry,
            state: &state,
            registry: &registry,
            max_code_file_size: 5 * 1024 * 1024,
            repo_language: None,
            extra_text_extensions: &[],
            resolved_processor: None,
            cache_client: None,
            index_config: &index_config,
            wal_warned_at: &wal_warned_at,
            stop: &stop,
        };
        let batch = [
            FileEvent::Created(dir),
            FileEvent::Deleted(file),
            FileEvent::Deleted(gone),
        ];
        assert!(matches!(
            process_batch(&ctx, &mut storage, &batch, &mut RetryQueue::new()),
            BatchStep::Continue
        ));
        let count = |name: &str| storage.get_function_by_name(name).unwrap().len();
        assert_eq!(count("new_folder"), 1, "живой файл пропал из индекса");
        assert_eq!(count("old_folder"), 0);
        assert_eq!(count("removed"), 0, "удалённый файл остался в индексе");
    }

    /// Папку переименовали, сменив только регистр: файл по прежнему имени папки
    /// на Windows и macOS открывается, но его удаление остаётся удалением.
    #[test]
    fn удаление_по_прежнему_регистру_папки_остаётся_удалением() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let file = root.join("pkg").join("main.py");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "x = 1\n").unwrap();
        let before = root.join("Pkg").join("main.py");
        let checked = deletions_checked_on_disk(
            &root,
            &[FileEvent::Deleted(before.clone()), FileEvent::Deleted(file)],
        );
        assert!(matches!(&checked[0], FileEvent::Deleted(path) if *path == before));
        assert!(matches!(&checked[1], FileEvent::Created(_)));
    }

    /// Сигнал о потере событий сверяет всё дерево: правка без собственного
    /// события попадает в индекс, кэш и статус обновляются как у пачки (#112).
    #[test]
    fn сигнал_потери_событий_запускает_сверку_всего_дерева() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("main.py");
        std::fs::write(&file, "def before_edit():\n    return 1\n").unwrap();
        let mut storage = Storage::open_in_memory().unwrap();
        Indexer::with_config(&mut storage, IndexConfig::default())
            .full_reindex(&root, true)
            .unwrap();
        // Правка, о которой наблюдатель не сообщил (событие потеряно).
        std::fs::write(&file, "def lost_event_function():\n    return 2\n").unwrap();
        let added = root.join("added.py");
        std::fs::write(&added, "def added_silently():\n    pass\n").unwrap();

        let entry = crate::daemon_core::config::parse_str(&format!(
            "[[paths]]\npath = '{}'\n",
            root.display()
        ))
        .unwrap()
        .paths
        .remove(0);
        let state = DaemonState::new();
        let registry = ParserRegistry::new_all();
        // Порог по умолчанию: одно событие обычно идёт пофайловым путём.
        let index_config = IndexConfig::default();
        assert!(index_config.bulk_batch_threshold > 1);
        let wal_warned_at = std::cell::Cell::new(None);
        let stop = AtomicBool::new(false);
        let ctx = BatchContext {
            path: &root,
            entry: &entry,
            state: &state,
            registry: &registry,
            max_code_file_size: 5 * 1024 * 1024,
            repo_language: None,
            extra_text_extensions: &[],
            resolved_processor: None,
            cache_client: None,
            index_config: &index_config,
            wal_warned_at: &wal_warned_at,
            stop: &stop,
        };
        let batch = [FileEvent::Rescan(root.clone(), "тест".into())];
        assert_eq!(rescan_reason(&batch), Some("тест"));
        assert!(collect_invalidate_paths(&root, &batch).is_empty());
        // Проход прочитал дерево целиком: прежняя запись о непрочитанном снята.
        let mut queue = RetryQueue::new();
        let ждал = vec![FileEvent::Modified(file.clone())];
        note_busy_retries(&mut queue, &[], ждал, std::time::Instant::now(), &root);
        assert!(matches!(
            process_batch(&ctx, &mut storage, &batch, &mut queue),
            BatchStep::Continue
        ));
        assert!(queue.is_empty());
        assert_eq!(
            storage
                .get_function_by_name("lost_event_function")
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            storage
                .get_function_by_name("added_silently")
                .unwrap()
                .len(),
            1
        );
        assert!(storage
            .get_function_by_name("before_edit")
            .unwrap()
            .is_empty());
        // Пачка без сигнала по-прежнему идёт пофайлово и сверку не запускает.
        assert_eq!(rescan_reason(&[FileEvent::Modified(file)]), None);
    }

    #[test]
    fn готово_только_когда_прошли_все_три_шага() {
        assert!(batch_outcome(true, 0, 0, 5, true).is_ok());
    }

    /// Предупреждение о застрявшем журнале WAL: только когда есть незакрытое
    /// чтение и журнал распух, и не чаще раза в десять минут.
    #[test]
    fn предупреждение_о_wal_только_по_делу_и_не_чаще_раза_в_десять_минут() {
        let now = std::time::Instant::now();
        assert!(!wal_warning_due(0, 100_000, None, now), "без busy молчим");
        assert!(
            !wal_warning_due(1, WAL_STUCK_WARN_FRAMES - 1, None, now),
            "мелкая помеха от читателя предупреждения не стоит"
        );
        assert!(wal_warning_due(1, WAL_STUCK_WARN_FRAMES, None, now));

        let warned = Some(now);
        assert!(!wal_warning_due(
            1,
            100_000,
            warned,
            now + std::time::Duration::from_secs(60)
        ));
        assert!(wal_warning_due(
            1,
            100_000,
            warned,
            now + WAL_STUCK_WARN_EVERY
        ));
    }

    /// Правка, которую не удалось записать, оставляет прежнюю запись целиком и
    /// ждёт повтора: с новым хешем и без функций файл не перечитал бы и перезапуск.
    #[test]
    fn failed_write_keeps_the_previous_record() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let mut storage = Storage::open_in_memory().unwrap();
        let registry = ParserRegistry::new_all();
        let ctx = ApplyContext {
            root: &root,
            registry: &registry,
            max_code_file_size: 102400,
            max_file_size: 102400,
            repo_language: None,
            extra_text_extensions: &[],
            exclude_dirs: &[],
        };
        let object = |label: &str| {
            format!(
                "<MetaDataObject><Catalog><Properties><Name>Товары</Name><Comment>{label}</Comment>\
                 </Properties></Catalog></MetaDataObject>"
            )
        };
        let (code, text) = (root.join("a.py"), root.join("n.txt"));
        let xml = root.join("Товары.xml");
        std::fs::write(&xml, object("before")).unwrap();
        std::fs::write(&code, "def before():\n    pass\n").unwrap();
        std::fs::write(&text, "oldmarker").unwrap();
        for file in [&code, &text, &xml] {
            let event = FileEvent::Created(file.clone());
            assert_eq!(
                apply_event(&mut storage, &event, &ctx),
                ApplyOutcome::Applied
            );
        }
        let hashes = |storage: &Storage| {
            ["a.py", "n.txt", "Товары.xml"].map(|path| {
                let file = storage.get_file_by_path(path).unwrap().unwrap();
                file.content_hash
            })
        };
        let previous = hashes(&storage);
        storage
            .conn()
            .execute_batch(
                "CREATE TRIGGER no_functions BEFORE INSERT ON functions
                 BEGIN SELECT RAISE(ABORT, 'нет записи'); END;
                 CREATE TRIGGER no_classes BEFORE INSERT ON classes
                 BEGIN SELECT RAISE(ABORT, 'нет записи'); END;
                 CREATE TRIGGER no_texts BEFORE INSERT ON text_contents
                 BEGIN SELECT RAISE(ABORT, 'нет записи'); END;",
            )
            .unwrap();

        std::fs::write(&code, "def after():\n    pass\n").unwrap();
        std::fs::write(&text, "newer marker").unwrap();
        std::fs::write(&xml, object("after")).unwrap();
        storage.begin_batch().unwrap();
        for file in [&code, &text, &xml] {
            let event = FileEvent::Modified(file.clone());
            assert_eq!(apply_event(&mut storage, &event, &ctx), ApplyOutcome::Busy);
        }
        storage.commit_batch().unwrap();

        assert_eq!(hashes(&storage), previous);
        assert_eq!(storage.get_function_by_name("before").unwrap().len(), 1);
        assert_eq!(storage.search_text("oldmarker", 10, None).unwrap().len(), 1);
        // Описание объекта осталось описанием, а не стало простым текстом.
        assert_eq!(storage.get_class_by_name("Товары").unwrap().len(), 1);
        let file = storage.get_file_by_path("Товары.xml").unwrap().unwrap();
        assert_eq!(file.language, "xml_1c");

        // Полный проход такие файлы не теряет: они названы для повтора.
        storage
            .conn()
            .execute_batch("DROP TRIGGER no_functions; DROP TRIGGER no_classes;")
            .unwrap();
        let result = Indexer::new(&mut storage)
            .full_reindex(&root, false)
            .unwrap();
        assert_eq!(result.unreadable_paths, ["n.txt"], "{:?}", result.errors);
        assert_eq!(storage.search_text("oldmarker", 10, None).unwrap().len(), 1);
        assert_eq!(storage.get_function_by_name("after").unwrap().len(), 1);
    }

    /// Файл стал двоичным под демоном: прежний текст уходит (issue #195).
    #[test]
    fn watcher_drops_text_of_file_turned_binary() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let file = root.join("n.txt");
        let mut storage = Storage::open_in_memory().unwrap();
        let registry = ParserRegistry::new_all();
        let ctx = ApplyContext {
            root: &root,
            registry: &registry,
            max_code_file_size: 102400,
            max_file_size: 102400,
            repo_language: None,
            extra_text_extensions: &[],
            exclude_dirs: &[],
        };
        std::fs::write(&file, "oldmarker").unwrap();
        apply_event(&mut storage, &FileEvent::Created(file.clone()), &ctx);
        assert_eq!(storage.search_text("oldmarker", 10, None).unwrap().len(), 1);
        std::fs::write(&file, b"\0\x01\x02").unwrap();
        assert_eq!(
            apply_event(&mut storage, &FileEvent::Modified(file), &ctx),
            ApplyOutcome::Applied
        );
        assert!(storage.get_file_by_path("n.txt").unwrap().is_none());
        assert!(storage
            .search_text("oldmarker", 10, None)
            .unwrap()
            .is_empty());
    }

    /// Регресс: слежение за файлами писало в индекс текстовый файл любого
    /// размера, хотя обход дерева такие файлы отбрасывает по `max_file_size`.
    /// Так в базу попали два файла по 354 МБ, и папка целиком ушла в статус
    /// «ошибка»: удалить их записи мешает защита от «архивной бомбы».
    /// Правило приёма теперь одно на оба пути — `file_types::size_allowed`.
    #[test]
    fn слежение_не_берёт_текстовый_файл_сверх_лимита() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("big.json"), "x".repeat(4096)).unwrap();
        std::fs::write(root.join("small.json"), "y".repeat(16)).unwrap();

        let mut storage = Storage::open_in_memory().unwrap();
        let registry = ParserRegistry::new_all();
        let apply_ctx = ApplyContext {
            root: &root,
            registry: &registry,
            max_code_file_size: 5 * 1024 * 1024,
            max_file_size: 1024,
            repo_language: None,
            extra_text_extensions: &[],
            exclude_dirs: &[],
        };

        for name in ["big.json", "small.json"] {
            apply_event(
                &mut storage,
                &FileEvent::Created(root.join(name)),
                &apply_ctx,
            );
        }

        assert!(
            storage.get_file_by_path("small.json").unwrap().is_some(),
            "файл в пределах лимита обязан попасть в индекс"
        );
        assert!(
            storage.get_file_by_path("big.json").unwrap().is_none(),
            "файл сверх лимита в индекс попадать не должен"
        );

        let changed = root.join("small.json");
        let needle = "yyyyyyyyyyyyyyyy";
        assert_eq!(storage.search_text(needle, 10, None).unwrap().len(), 1);
        std::fs::write(&changed, "x".repeat(4096)).unwrap();
        assert_eq!(
            apply_event(
                &mut storage,
                &FileEvent::Modified(changed.clone()),
                &apply_ctx
            ),
            ApplyOutcome::Applied
        );
        assert!(storage.get_file_by_path("small.json").unwrap().is_none());
        assert!(storage.search_text(needle, 10, None).unwrap().is_empty());

        std::fs::write(&changed, "newmarker").unwrap();
        assert_eq!(
            apply_event(&mut storage, &FileEvent::Modified(changed), &apply_ctx),
            ApplyOutcome::Applied
        );
        assert_eq!(storage.search_text("newmarker", 10, None).unwrap().len(), 1);
        assert!(storage.search_text(needle, 10, None).unwrap().is_empty());
    }

    /// Регресс: демон индексирует с отложенным полнотекстом (`defer_fts`), а
    /// дособирал его только при старте. Крупная пачка во время работы шла
    /// полным проходом в пакетном режиме, ставила отметку «полнотекст не
    /// собран» — и `search_*` оставались закрытыми до перезапуска демона.
    /// Теперь проход пачки полнотекст не откладывает, а отметку, оставшуюся
    /// от оборванной досборки на старте, дособирает.
    #[test]
    fn полный_проход_пачки_оставляет_полнотекст_собранным() {
        for leftover in [false, true] {
            полный_проход_пачки_с_отметкой(leftover);
        }
    }

    fn полный_проход_пачки_с_отметкой(leftover: bool) {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("main.py");
        let text = root.join("readme.md");
        std::fs::write(&file, "def before_edit():\n    return 1\n").unwrap();
        std::fs::write(&text, "прежний текст").unwrap();

        let mut storage = Storage::open_file(&tmp.path().join("index.db")).unwrap();
        Indexer::with_config(&mut storage, IndexConfig::default())
            .full_reindex(&root, true)
            .unwrap();
        assert!(!storage.fts_build_pending());
        if leftover {
            storage.set_fts_build_pending(true).unwrap();
        }

        std::fs::write(
            &file,
            "def after_edit_function():\n    return 2\n\n\ndef second():\n    pass\n",
        )
        .unwrap();
        std::fs::write(&text, "складской резерв").unwrap();

        let entry = crate::daemon_core::config::parse_str(&format!(
            "[[paths]]\npath = '{}'\n",
            root.display()
        ))
        .unwrap()
        .paths
        .remove(0);
        let state = DaemonState::new();
        let registry = ParserRegistry::new_all();
        // Порог 0 — пакетный режим на любом числе файлов, как у крупной пачки.
        let index_config = IndexConfig {
            bulk_threshold: 0,
            defer_fts: true,
            ..Default::default()
        };
        let wal_warned_at = std::cell::Cell::new(None);
        let stop = AtomicBool::new(false);
        let ctx = BatchContext {
            path: &root,
            entry: &entry,
            state: &state,
            registry: &registry,
            max_code_file_size: 5 * 1024 * 1024,
            repo_language: None,
            extra_text_extensions: &[],
            resolved_processor: None,
            cache_client: None,
            index_config: &index_config,
            wal_warned_at: &wal_warned_at,
            stop: &stop,
        };

        process_batch_full_pass(
            &ctx,
            &mut storage,
            &[
                FileEvent::Modified(file.clone()),
                FileEvent::Modified(text.clone()),
            ],
            &mut RetryQueue::new(),
            std::time::Instant::now(),
            String::new(),
        );

        assert!(
            !storage.fts_build_pending(),
            "после полного прохода пачки полнотекст обязан быть собран (leftover={leftover})"
        );
        assert!(
            !storage
                .search_functions("after_edit_function", 10, None)
                .unwrap()
                .is_empty(),
            "поиск находит функцию из пачки без перезапуска демона (leftover={leftover})"
        );
        assert!(
            !storage
                .search_text("складской", 10, None)
                .unwrap()
                .is_empty(),
            "текстовый поиск видит новый текст (leftover={leftover})"
        );
        assert!(
            storage.search_text("прежний", 10, None).unwrap().is_empty(),
            "прежний текст из полнотекста снят (leftover={leftover})"
        );
    }

    /// #159: обновление надстройки прервано или упало после записи файлов — точечного
    /// обновления следующей пачки мало, надстройка пересобирается целиком.
    #[test]
    fn незавершённое_обновление_надстройки_лечит_полный_пересбор() {
        #[derive(Default)]
        struct Counter {
            broken: AtomicBool,
            calls: std::sync::Mutex<Vec<&'static str>>,
        }
        impl LanguageProcessor for Counter {
            fn name(&self) -> &str {
                "bsl"
            }
            fn index_extras(&self, _: &Path, _: &mut Storage) -> anyhow::Result<()> {
                self.calls.lock().unwrap().push("целиком");
                Ok(())
            }
            fn index_extras_for_files(
                &self,
                _: &Path,
                _: &mut Storage,
                _: &[PathBuf],
                _: &[PathBuf],
            ) -> anyhow::Result<()> {
                self.calls.lock().unwrap().push("точечно");
                anyhow::ensure!(!self.broken.load(Ordering::Acquire), "обрыв");
                Ok(())
            }
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("x.bsl");
        std::fs::write(&file, "").unwrap();
        let mut storage = Storage::open_file(&tmp.path().join("index.db")).unwrap();
        storage.set_extras_build_complete(true).unwrap();
        let entry = crate::daemon_core::config::parse_str(&format!(
            "[[paths]]\npath = '{}'\n",
            root.display()
        ))
        .unwrap()
        .paths
        .remove(0);
        let state = DaemonState::new();
        let registry = ParserRegistry::new_all();
        let index_config = IndexConfig::default();
        let wal_warned_at = std::cell::Cell::new(None);
        let stop = AtomicBool::new(false);
        let counter = Arc::new(Counter::default());
        let processor: Arc<dyn LanguageProcessor> = counter.clone();
        let ctx = BatchContext {
            path: &root,
            entry: &entry,
            state: &state,
            registry: &registry,
            max_code_file_size: 5 * 1024 * 1024,
            repo_language: Some("bsl"),
            extra_text_extensions: &[],
            resolved_processor: Some(&processor),
            cache_client: None,
            index_config: &index_config,
            wal_warned_at: &wal_warned_at,
            stop: &stop,
        };
        let batch = [FileEvent::Modified(file)];
        let mut left_stale = Vec::new();
        for broken in [true, false, false] {
            counter.broken.store(broken, Ordering::Release);
            process_batch(&ctx, &mut storage, &batch, &mut RetryQueue::new());
            left_stale.push(storage.extras_stale().unwrap());
        }
        assert_eq!(left_stale, [true, false, false]);
        assert_eq!(
            *counter.calls.lock().unwrap(),
            ["точечно", "целиком", "точечно"]
        );
    }

    /// Регресс: созданную, переименованную или подменённую папку ОС отдаёт одним
    /// событием. Ядро раскрывало её само, а надстройка получала путь папки и
    /// файлы внутри не видела: у модулей из новой папки не было ни вызовов, ни
    /// прочих данных 1С до полной переиндексации.
    #[test]
    fn надстройка_получает_файлы_папки_пришедшей_одним_событием() {
        #[derive(Default)]
        struct Recorder(std::sync::Mutex<Vec<(Vec<PathBuf>, Vec<PathBuf>)>>);
        impl LanguageProcessor for Recorder {
            fn name(&self) -> &str {
                "bsl"
            }
            fn index_extras_for_files(
                &self,
                _repo_root: &Path,
                _storage: &mut Storage,
                changed: &[PathBuf],
                deleted: &[PathBuf],
            ) -> anyhow::Result<()> {
                self.0
                    .lock()
                    .unwrap()
                    .push((changed.to_vec(), deleted.to_vec()));
                Ok(())
            }
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(root.join("a/Ext")).unwrap();
        std::fs::write(root.join("a/Ext/x.bsl"), "").unwrap();
        std::fs::write(root.join("a/Ext/y.bsl"), "").unwrap();

        let mut storage = Storage::open_file(&tmp.path().join("index.db")).unwrap();
        let entry = crate::daemon_core::config::parse_str(&format!(
            "[[paths]]\npath = '{}'\n",
            root.display()
        ))
        .unwrap()
        .paths
        .remove(0);
        let state = DaemonState::new();
        let registry = ParserRegistry::new_all();
        let index_config = IndexConfig::default();
        let wal_warned_at = std::cell::Cell::new(None);
        let stop = AtomicBool::new(false);
        let recorder = Arc::new(Recorder::default());
        let processor: Arc<dyn LanguageProcessor> = recorder.clone();
        let ctx = BatchContext {
            path: &root,
            entry: &entry,
            state: &state,
            registry: &registry,
            max_code_file_size: 5 * 1024 * 1024,
            repo_language: Some("bsl"),
            extra_text_extensions: &[],
            resolved_processor: Some(&processor),
            cache_client: None,
            index_config: &index_config,
            wal_warned_at: &wal_warned_at,
            stop: &stop,
        };
        let mut seen = |batch: &[FileEvent]| {
            process_batch(&ctx, &mut storage, batch, &mut RetryQueue::new());
            recorder.0.lock().unwrap().pop().unwrap()
        };
        let (x, y) = (root.join("a/Ext/x.bsl"), root.join("a/Ext/y.bsl"));

        let (changed, deleted) = seen(&[FileEvent::Created(root.join("a"))]);
        assert!(
            changed.contains(&x) && changed.contains(&y),
            "созданная папка: {changed:?}"
        );
        assert!(deleted.is_empty(), "созданная папка: {deleted:?}");

        // Папку подменили другой с тем же именем: файла `y` в ней нет.
        std::fs::remove_file(&y).unwrap();
        let (changed, deleted) = seen(&[FileEvent::Created(root.join("a"))]);
        assert!(changed.contains(&x), "подменённая папка: {changed:?}");
        assert_eq!(deleted, [y], "подменённая папка");

        std::fs::rename(root.join("a"), root.join("b")).unwrap();
        let (changed, deleted) = seen(&[
            FileEvent::Deleted(root.join("a")),
            FileEvent::Created(root.join("b")),
        ]);
        assert!(
            changed.contains(&root.join("b/Ext/x.bsl")),
            "переименованная папка: {changed:?}"
        );
        assert!(deleted.contains(&x), "переименованная папка: {deleted:?}");
        let files: Vec<String> = storage
            .conn()
            .prepare("SELECT path FROM files")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(files, ["b/Ext/x.bsl"]);

        // #193: место файла заняла папка с тем же именем, а потом наоборот.
        // Удаление в пачку не попало: его заменило создание.
        let mut seen = |batch: &[FileEvent]| {
            process_batch(&ctx, &mut storage, batch, &mut RetryQueue::new());
            recorder.0.lock().unwrap().pop().unwrap()
        };
        let path = root.join("b/Ext/x.bsl");
        let inner = path.join("z.bsl");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(&inner, "").unwrap();
        let (changed, deleted) = seen(&[FileEvent::Created(path.clone())]);
        assert_eq!(changed, std::slice::from_ref(&inner), "файл стал папкой");
        assert_eq!(deleted, std::slice::from_ref(&path), "файл стал папкой");

        std::fs::rename(&path, tmp.path().join("away")).unwrap();
        std::fs::write(&path, "").unwrap();
        let (changed, deleted) = seen(&[FileEvent::Created(path.clone())]);
        assert_eq!(changed, std::slice::from_ref(&path), "папка стала файлом");
        assert_eq!(deleted, [inner], "папка стала файлом");
        let files: Vec<String> = storage
            .conn()
            .prepare("SELECT path FROM files")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(files, ["b/Ext/x.bsl"]);
    }

    /// Регресс: раскрытие созданной/переименованной папки пропускало только
    /// встроенный `EXCLUDE_DIRS`, а пользовательские `exclude_dirs` из
    /// `.code-index/config.json` игнорировало — и исключённая папка попадала
    /// в индекс через события демона.
    #[test]
    fn раскрытие_созданной_папки_уважает_пользовательские_исключения() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        std::fs::write(root.join("vendor/mod.py"), "x = 1\n").unwrap();

        let mut storage = Storage::open_in_memory().unwrap();
        let registry = ParserRegistry::new_all();
        let exclude_dirs = vec!["vendor".to_string()];
        let apply_ctx = ApplyContext {
            root: &root,
            registry: &registry,
            max_code_file_size: 5 * 1024 * 1024,
            max_file_size: 1024 * 1024,
            repo_language: None,
            extra_text_extensions: &[],
            exclude_dirs: &exclude_dirs,
        };

        let outcome = apply_event(
            &mut storage,
            &FileEvent::Created(root.join("vendor")),
            &apply_ctx,
        );
        assert_eq!(outcome, ApplyOutcome::Applied);
        assert!(
            storage.get_file_by_path("vendor/mod.py").unwrap().is_none(),
            "файл из исключённой папки не должен попасть в индекс"
        );
    }

    /// Вложенная исключённая папка: событие пришло на `app/`, но `app/vendor`
    /// тоже пропускается — фильтр проверяет весь путь относительно корня.
    #[test]
    fn раскрытие_папки_уважает_вложенные_исключения() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join("app/vendor")).unwrap();
        std::fs::write(root.join("app/main.py"), "y = 2\n").unwrap();
        std::fs::write(root.join("app/vendor/x.py"), "z = 3\n").unwrap();

        let mut storage = Storage::open_in_memory().unwrap();
        let registry = ParserRegistry::new_all();
        let exclude_dirs = vec!["vendor".to_string()];
        let apply_ctx = ApplyContext {
            root: &root,
            registry: &registry,
            max_code_file_size: 5 * 1024 * 1024,
            max_file_size: 1024 * 1024,
            repo_language: None,
            extra_text_extensions: &[],
            exclude_dirs: &exclude_dirs,
        };

        apply_event(
            &mut storage,
            &FileEvent::Created(root.join("app")),
            &apply_ctx,
        );
        assert!(
            storage.get_file_by_path("app/main.py").unwrap().is_some(),
            "обычный файл из созданной папки обязан попасть в индекс"
        );
        assert!(
            storage
                .get_file_by_path("app/vendor/x.py")
                .unwrap()
                .is_none(),
            "файл из вложенной исключённой папки не должен попасть в индекс"
        );
    }

    /// Ограничение не задано — слот не нужен, воркер идёт дальше без ожидания.
    #[tokio::test]
    async fn без_ограничения_слот_не_требуется() {
        assert!(acquire_initial_slot(None, Arc::new(AtomicBool::new(false)))
            .await
            .unwrap()
            .is_none());
    }

    /// Обычный ход: свободный слот выдаётся.
    #[tokio::test]
    async fn свободный_слот_выдаётся() {
        let sem = Arc::new(Semaphore::new(1));
        assert!(
            acquire_initial_slot(Some(sem), Arc::new(AtomicBool::new(false)))
                .await
                .unwrap()
                .is_some()
        );
    }

    /// Регресс S-4: на закрытом семафоре раньше была паника `expect("semaphore
    /// closed")`. Закрывают его только при остановке демона — это штатный
    /// исход, воркер обязан выйти тихо.
    #[tokio::test]
    async fn закрытый_семафор_даёт_ошибку_а_не_панику() {
        let sem = Arc::new(Semaphore::new(1));
        sem.close();
        assert!(matches!(
            acquire_initial_slot(Some(sem), Arc::new(AtomicBool::new(false))).await,
            Err(SlotClosed)
        ));
    }

    #[test]
    fn собственный_и_общий_сигналы_останавливают_worker() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(4);
        let mut first_rx = shutdown_tx.subscribe();
        let mut second_rx = shutdown_tx.subscribe();
        let first_stop = AtomicBool::new(false);
        let second_stop = AtomicBool::new(false);

        first_stop.store(true, Ordering::Release);
        assert!(shutdown_received(&mut first_rx, &first_stop));
        assert!(!shutdown_received(&mut second_rx, &second_stop));

        shutdown_tx.send(()).unwrap();
        assert!(shutdown_received(&mut second_rx, &second_stop));
    }

    #[tokio::test]
    async fn собственный_сигнал_штатно_завершает_задачу_worker() {
        let tmp = tempfile::TempDir::new().unwrap();
        let entry = crate::daemon_core::config::parse_str(&format!(
            "[[paths]]\npath = '{}'\n",
            tmp.path().display()
        ))
        .unwrap()
        .paths
        .remove(0);
        let cfg = crate::daemon_core::config::DaemonFileConfig::default();
        let state = DaemonState::new();
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let stop = Arc::new(AtomicBool::new(true));

        let handle = tokio::task::spawn_blocking(move || {
            run_worker(
                entry,
                state,
                shutdown_tx.subscribe(),
                stop,
                WorkerOptions {
                    initial_limiter: None,
                    indexer_section: cfg.indexer,
                    processor_registry: None,
                    cache_client: None,
                },
            );
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("worker должен заметить собственный сигнал")
            .unwrap();
    }

    #[test]
    fn провал_фиксации_не_даёт_готово() {
        let err = batch_outcome(false, 0, 0, 5, true).unwrap_err();
        assert!(err.contains("фиксация"), "текст: {err}");
    }

    /// Регресс S-2: одна неудачная запись раньше молча тонула в журнале, а папка
    /// объявлялась готовой на неполном срезе.
    #[test]
    fn частично_применённый_батч_не_даёт_готово() {
        let err = batch_outcome(true, 2, 0, 7, true).unwrap_err();
        assert!(err.contains("2 из 7"), "текст: {err}");
    }

    /// Регресс S-3: тела функций свежие, граф вызовов отстал — «готово» на таком
    /// срезе вводит в заблуждение, и признака рассогласования в выдаче нет.
    #[test]
    fn провал_пересборки_extras_не_даёт_готово() {
        let err = batch_outcome(true, 0, 0, 3, false).unwrap_err();
        assert!(err.contains("extras"), "текст: {err}");
    }

    /// Когда провалено несколько шагов сразу — сообщаем о самом раннем:
    /// без фиксации остальные причины вторичны.
    #[test]
    fn провал_фиксации_важнее_прочих_причин() {
        let err = batch_outcome(false, 3, 0, 3, false).unwrap_err();
        assert!(err.contains("фиксация"), "текст: {err}");
    }

    /// Занятый файл поставлен на повтор — в тексте это должно быть сказано,
    /// иначе «остались в индексе прежней версии» читается как потеря.
    #[test]
    fn занятые_файлы_названы_отдельно() {
        let err = batch_outcome(true, 0, 1, 7, true).unwrap_err();
        assert!(err.contains("не прочитано файлов: 1"), "текст: {err}");
        assert!(err.contains("повтор"), "текст: {err}");
    }

    fn занятый(путь: &str) -> FileEvent {
        FileEvent::Modified(PathBuf::from(путь))
    }

    /// Срок повтора подошёл, своего события по файлу больше нет — он обязан
    /// попасть в пачку сам. Иначе повтор дождётся правки чужого файла, а её на
    /// законченной выгрузке уже не будет.
    #[test]
    fn созревший_повтор_попадает_в_пачку_сам() {
        let now = std::time::Instant::now();
        let mut retries = std::collections::HashMap::new();
        let busy = vec![занятый("C:/repo/Configuration.xml")];
        note_busy_retries(&mut retries, &[], busy, now, Path::new("C:/repo"));

        // Сразу срок не подошёл — пачка пустая.
        let (пачка, добавлено) = with_due_retries(Vec::new(), &retries, now);
        assert!(пачка.is_empty() && добавлено == 0);

        // Через паузу первой попытки — файл сам просится в работу.
        let позже = now + std::time::Duration::from_secs(BUSY_RETRY_DELAYS_SEC[0] + 1);
        let (пачка, добавлено) = with_due_retries(Vec::new(), &retries, позже);
        assert_eq!(добавлено, 1);
        assert_eq!(пачка.len(), 1);
    }

    /// Файл пришёл своим событием — вторым экземпляром из очереди его в ту же
    /// пачку класть нельзя: он был бы разобран и записан дважды.
    #[test]
    fn пришедший_своим_событием_не_дублируется() {
        let now = std::time::Instant::now();
        let mut retries = std::collections::HashMap::new();
        note_busy_retries(
            &mut retries,
            &[],
            vec![занятый("C:/repo/Configuration.xml")],
            now,
            Path::new("C:/repo"),
        );
        let позже = now + std::time::Duration::from_secs(600);
        let (пачка, добавлено) =
            with_due_retries(vec![занятый("C:/repo/Configuration.xml")], &retries, позже);
        assert_eq!(добавлено, 0);
        assert_eq!(пачка.len(), 1);
    }

    /// Файл прочитался — запись о повторе должна исчезнуть, иначе он будет
    /// перечитываться по кругу до конца жизни демона.
    #[test]
    fn удачная_попытка_снимает_файл_с_очереди() {
        let now = std::time::Instant::now();
        let mut retries = std::collections::HashMap::new();
        let событие = занятый("C:/repo/Configuration.xml");
        note_busy_retries(
            &mut retries,
            &[],
            vec![событие.clone()],
            now,
            Path::new("C:/repo"),
        );
        assert_eq!(retries.len(), 1);

        // Тот же файл в пачке, среди занятых его нет — значит применён.
        note_busy_retries(
            &mut retries,
            &[событие],
            Vec::new(),
            now,
            Path::new("C:/repo"),
        );
        assert!(retries.is_empty());
    }

    /// Частые повторы кончаются: папка файл больше не ждёт, но запись остаётся в
    /// очереди на редкие повторы и видна в списке (issue #195).
    #[test]
    fn после_частых_повторов_файл_остаётся_в_списке() {
        let now = std::time::Instant::now();
        let root = Path::new("C:/repo");
        let событие = занятый("C:/repo/Configuration.xml");
        let mut retries = RetryQueue::new();
        for _ in 0..BUSY_RETRY_DELAYS_SEC.len() {
            note_busy_retries(&mut retries, &[], vec![событие.clone()], now, root);
            assert_eq!(waiting_files(&retries), 1);
        }
        note_busy_retries(&mut retries, &[], vec![событие.clone()], now, root);
        assert_eq!(waiting_files(&retries), 0);
        let список = unread_files(&retries, root).unwrap();
        assert_eq!(
            (список.count, список.paths),
            (1, vec!["Configuration.xml".into()])
        );
        let запись = retries.values().next().unwrap();
        assert_eq!(запись.due, now + UNREAD_RETRY_EVERY);

        // Новое событие по этому файлу: повторы снова частые, папка открыта.
        note_busy_retries(&mut retries, &[], vec![событие], now, root);
        assert_eq!(retries.values().next().unwrap().attempts, 1);
        assert_eq!(waiting_files(&retries), 0);

        // Папку с файлом удалили — ждать нечего.
        let удаление = [FileEvent::Deleted(root.to_path_buf())];
        note_busy_retries(&mut retries, &удаление, Vec::new(), now, root);
        assert!(unread_files(&retries, root).is_none());
    }

    /// Закрыть файл для чтения. На Windows — монопольный захват, пока жив
    /// возвращённый файл; на Unix — права, возвращаемые `открыть`.
    fn закрыть(path: &Path) -> Option<std::fs::File> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let файл = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(path);
            Some(файл.unwrap())
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o0)).unwrap();
            None
        }
    }

    fn открыть(path: &Path, захват: Option<std::fs::File>) {
        drop(захват);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let _ = path;
    }

    /// Issue #195: удачная правка другого файла не объявляет готовой папку, где
    /// ждут непрочитанный. Когда частые повторы кончились, папка готова, а файл
    /// назван в состоянии; прочитан — из состояния исчезает.
    #[test]
    fn непрочитанный_файл_держит_папку_и_остаётся_в_состоянии() {
        for full_pass in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let root = tmp.path().join("repo");
            std::fs::create_dir_all(&root).unwrap();
            let (a, b) = (root.join("a.py"), root.join("b.py"));
            std::fs::write(&a, "def old_a(): pass\n").unwrap();
            std::fs::write(&b, "def old_b(): pass\n").unwrap();
            let mut storage = Storage::open_in_memory().unwrap();
            Indexer::with_config(&mut storage, IndexConfig::default())
                .full_reindex(&root, true)
                .unwrap();
            let entry = crate::daemon_core::config::parse_str(&format!(
                "[[paths]]\npath = '{}'\n",
                root.display()
            ))
            .unwrap()
            .paths
            .remove(0);
            let state = DaemonState::new();
            let registry = ParserRegistry::new_all();
            let index_config = IndexConfig {
                bulk_batch_threshold: if full_pass { 0 } else { 2000 },
                ..IndexConfig::default()
            };
            let wal_warned_at = std::cell::Cell::new(None);
            let stop = AtomicBool::new(false);
            let ctx = BatchContext {
                path: &root,
                entry: &entry,
                state: &state,
                registry: &registry,
                max_code_file_size: 5 * 1024 * 1024,
                repo_language: None,
                extra_text_extensions: &[],
                resolved_processor: None,
                cache_client: None,
                index_config: &index_config,
                wal_warned_at: &wal_warned_at,
                stop: &stop,
            };
            let mut queue = RetryQueue::new();
            let mut step = |storage: &mut Storage, path: &Path| {
                let batch = [FileEvent::Modified(path.to_path_buf())];
                process_batch(&ctx, storage, &batch, &mut queue);
                let rt = tokio_block_on_value(state.get(&root)).unwrap();
                (rt.status, rt.unread_files.map_or(0, |u| u.count))
            };

            std::fs::write(&a, "def edited_a_longer(): pass\n").unwrap();
            let захват = закрыть(&a);
            if std::fs::File::open(&a).is_ok() {
                return; // Под root права чтение не закрывают.
            }
            assert_eq!(step(&mut storage, &a), (PathStatus::Error, 1));
            std::fs::write(&b, "def edited_b_longer(): pass\n").unwrap();
            assert_eq!(step(&mut storage, &b), (PathStatus::Error, 1));
            for _ in 0..=BUSY_RETRY_DELAYS_SEC.len() {
                step(&mut storage, &a);
            }
            assert_eq!(step(&mut storage, &b), (PathStatus::Ready, 1));

            открыть(&a, захват);
            assert_eq!(step(&mut storage, &a), (PathStatus::Ready, 0));
            let found = |name| !storage.get_function_by_name(name).unwrap().is_empty();
            assert!(found("edited_a_longer") && found("edited_b_longer") && !found("old_a"));
        }
    }

    /// Редкий повтор не выводит папку из `ready`, пока файл не открывается.
    #[test]
    fn редкий_повтор_сначала_проверяет_что_файл_открывается() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("a.py");
        std::fs::write(&path, "x = 1\n").unwrap();
        let now = std::time::Instant::now();
        let mut queue = RetryQueue::new();
        for _ in 0..=BUSY_RETRY_DELAYS_SEC.len() {
            let событие = vec![FileEvent::Modified(path.clone())];
            note_busy_retries(&mut queue, &[], событие, now, tmp.path());
        }
        let срок = now + UNREAD_RETRY_EVERY;
        let захват = закрыть(&path);
        if std::fs::File::open(&path).is_err() {
            postpone_unreadable(&mut queue, срок);
            assert_eq!(queue[&path].due, срок + UNREAD_RETRY_EVERY);
        }
        открыть(&path, захват);
        let позже = срок + UNREAD_RETRY_EVERY;
        postpone_unreadable(&mut queue, позже);
        assert_eq!(with_due_retries(Vec::new(), &queue, позже).1, 1);
    }

    /// Сброс не удался - пустой файл на диске не заменяет собранную базу.
    #[test]
    fn failed_flush_does_not_open_the_empty_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let built = || {
            let storage = Storage::open_in_memory().unwrap();
            storage
                .conn()
                .execute(
                    "INSERT INTO files (path, content_hash, language) VALUES ('a.rs', 'h', 'rust')",
                    [],
                )
                .unwrap();
            storage
        };
        // Копия поверх базы с WAL и другим размером страницы невозможна, а
        // открывается такой файл как обычно.
        let refused = tmp.path().join("refused.db");
        rusqlite::Connection::open(&refused)
            .unwrap()
            .execute_batch(
                "PRAGMA page_size = 1024; PRAGMA journal_mode = WAL; CREATE TABLE other (a);",
            )
            .unwrap();
        drop(Storage::open_file(&refused).unwrap());
        let mut left = 2;
        let refusal = move_to_disk(built(), &refused, |_| {
            left -= 1;
            left > 0
        });
        assert!(refusal.is_err() && left == 0, "отказ повторён дважды");

        let db = tmp.path().join("index.db");
        drop(move_to_disk(built(), &db, |_| false).unwrap());
        assert!(db_has_data(&db));

        // Причина ушла между попытками: собранное записано без новой индексации.
        let freed = move_to_disk(built(), &refused, |_| {
            for tail in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(tmp.path().join(format!("refused.db{tail}")));
            }
            true
        });
        drop(freed.unwrap());
        assert!(db_has_data(&refused));
    }

    /// Пустая база, созданная сервером выдачи заранее, не должна считаться
    /// уже проиндексированной: иначе первичная индексация выдаётся в журнале
    /// за сверку изменений, а хранилище открывается на диске вместо памяти.
    #[test]
    fn пустая_база_от_сервера_выдачи_данными_не_считается() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("index.db");

        assert!(!db_has_data(&db), "файла ещё нет — данных нет");

        // Ровно то, что делает сервер выдачи: создать файл со схемой и закрыть.
        drop(Storage::open_file(&db).unwrap());
        assert!(db.exists(), "файл базы создан");
        assert!(
            !db_has_data(&db),
            "схема без записей — это не проиндексированная папка"
        );

        let storage = Storage::open_file(&db).unwrap();
        storage
            .conn()
            .execute(
                "INSERT INTO files (path, content_hash, language) VALUES ('a.rs', 'h', 'rust')",
                [],
            )
            .unwrap();
        drop(storage);
        assert!(db_has_data(&db), "появилась запись о файле — база рабочая");
    }
}

fn shutdown_received(rx: &mut tokio::sync::broadcast::Receiver<()>, stop: &AtomicBool) -> bool {
    stop.load(Ordering::Acquire) || matches!(rx.try_recv(), Ok(()))
}

/// Причина сверки всего дерева, если наблюдатель прислал такой сигнал.
fn rescan_reason(batch: &[FileEvent]) -> Option<&str> {
    batch.iter().find_map(|event| match event {
        FileEvent::Rescan(_, reason) => Some(reason.as_str()),
        _ => None,
    })
}

/// Пачка, в которой удаление пути, лежащего на диске, заменено его появлением.
///
/// Если папку переименовали и тут же удалили файл внутри неё, ОС сообщает об
/// этом удалении по прежнему имени папки. Когда под прежним именем уже лежит
/// новая папка, такое событие относится к чужому файлу: применённое после
/// раскрытия новой папки, оно выбрасывало из индекса живой файл.
///
/// Имя сверяется целиком, вместе с папками: после смены регистра в имени папки
/// файл по прежнему пути на нечувствительной к регистру ФС тоже открывается.
fn deletions_checked_on_disk(root: &Path, batch: &[FileEvent]) -> Vec<FileEvent> {
    use crate::watcher::{entry_kind_in_root, name_present_exactly, EntryKind};
    batch
        .iter()
        .map(|event| match event {
            FileEvent::Deleted(path)
                if matches!(
                    entry_kind_in_root(root, path),
                    EntryKind::File | EntryKind::Dir
                ) && path
                    .ancestors()
                    .take_while(|part| *part != root)
                    .all(name_present_exactly) =>
            {
                FileEvent::Created(path.clone())
            }
            other => other.clone(),
        })
        .collect()
}

/// Удаление пути, которого нет в индексе ни как файла, ни как каталога.
///
/// Наблюдатель пропускает любой исчезнувший путь: исчезнуть мог каталог с
/// точкой в имени, а по расширению его не отличить (issue #116). Рабочие
/// файлы соседних процессов (журнал SQLite и т. п.) тоже исчезают постоянно;
/// такое удаление ничего не меняет, и будить ради него обработку пачки
/// незачем. Два индексированных запроса на событие.
fn is_noop_deletion(storage: &Storage, root: &Path, event: &FileEvent) -> bool {
    let FileEvent::Deleted(abs) = event else {
        return false;
    };
    let Ok(rel) = abs.strip_prefix(root) else {
        return false;
    };
    let key = rel.to_string_lossy().replace('\\', "/");
    if key.is_empty() || !matches!(storage.get_file_id_by_path(&key), Ok(None)) {
        return false;
    }
    // Тот же двоичный диапазон, что при сборе детей исчезнувшего каталога.
    storage
        .conn()
        .query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM files WHERE path >= ?1 AND path < ?2)",
            rusqlite::params![format!("{key}/"), format!("{key}0")],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
}

/// Собрать список относительных file_path из batch'а FS-событий для отправки
/// в `cache-ci` через `POST /invalidate {file_paths}`.
///
/// Используются ВСЕ типы событий — Modified/Created/Deleted: cache_entries,
/// зависящие от удалённого файла, также должны быть снесены. Дубликаты
/// (несколько событий по одному файлу в одном batch) дедуплицируются.
/// Пути приводятся к forward-slash формату (совпадает с тем, что daemon
/// записал в SQLite через `rel_path.replace('\\', "/")`).
fn collect_invalidate_paths(root: &PathBuf, batch: &[FileEvent]) -> Vec<String> {
    use std::collections::HashSet;
    let mut set: HashSet<String> = HashSet::new();
    for event in batch {
        let abs = match event {
            FileEvent::Modified(p) | FileEvent::Created(p) | FileEvent::Deleted(p) => p,
            // Сверка всего дерева сбрасывает кэш репозитория целиком.
            FileEvent::Rescan(..) => continue,
        };
        let rel = abs
            .strip_prefix(root)
            .unwrap_or(abs)
            .to_string_lossy()
            .replace('\\', "/");
        if !rel.is_empty() {
            set.insert(rel);
        }
    }
    set.into_iter().collect()
}

/// Собрать (rel_path, observed_mtime) для Modified/Created событий батча — вход
/// для раннего `mark-dirty` (write-triggered ленивая ревалидация, #1471).
///
/// Deleted пропускаем: mtime у удалённого файла нет, его кэш-записи закрывает
/// `invalidate` после commit. `mtime` читается прямым `stat` (worker co-located
/// с файлами) — unix-секунды, та же семантика, что у `files.mtime` в индексе.
/// Дедуп по пути; при нескольких событиях по одному файлу берём максимум mtime.
/// Forward-slash формат совпадает с rel_path в SQLite и с `dependent_files`.
fn collect_dirty_paths(root: &PathBuf, batch: &[FileEvent]) -> Vec<(String, i64)> {
    use std::collections::HashMap;
    let mut map: HashMap<String, i64> = HashMap::new();
    for event in batch {
        let abs = match event {
            FileEvent::Modified(p) | FileEvent::Created(p) => p,
            FileEvent::Deleted(_) | FileEvent::Rescan(..) => continue,
        };
        let mtime = match std::fs::metadata(abs)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
        {
            Some(m) => m,
            None => continue, // файл уже исчез (atomic save .tmp→rename) — пропустим
        };
        let rel = abs
            .strip_prefix(root)
            .unwrap_or(abs)
            .to_string_lossy()
            .replace('\\', "/");
        if rel.is_empty() {
            continue;
        }
        map.entry(rel)
            .and_modify(|e| {
                if mtime > *e {
                    *e = mtime;
                }
            })
            .or_insert(mtime);
    }
    map.into_iter().collect()
}

/// Дособрать отложенный полнотекст (см. `IndexConfig::defer_fts`). Провал папку
/// не роняет: `search_*` остаются закрытыми отметкой `fts_build_pending`, сборку
/// повторит следующий полный проход или запуск демона.
fn build_deferred_fts(storage: &Storage, path: &Path) {
    let t0 = std::time::Instant::now();
    crate::logging::stage_begin("полнотекстовый поиск");
    let outcome = storage.build_fts_deferred();
    crate::logging::stage_done("полнотекстовый поиск", t0.elapsed());
    match outcome {
        Ok(()) => tracing::info!(
            "[{}] отложенный полнотекстовый поиск собран за {} мс",
            path.display(),
            t0.elapsed().as_millis()
        ),
        Err(e) => tracing::warn!(
            "[{}] сборка отложенного полнотекста упала: {}. \
             Поиск останется закрытым до следующего полного прохода или запуска демона.",
            path.display(),
            e
        ),
    }
}

fn tokio_block_on<F: std::future::Future<Output = ()>>(fut: F) {
    tokio_block_on_value::<(), F>(fut);
}

fn tokio_block_on_value<T, F: std::future::Future<Output = T>>(fut: F) -> T {
    // Worker запускается внутри spawn_blocking, поэтому tokio runtime существует
    // и мы можем получить текущий handle.
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.block_on(fut)
    } else {
        // На случай запуска вне tokio (тесты) — собираем одноразовый runtime.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("create fallback tokio runtime");
        rt.block_on(fut)
    }
}

/// Имена этапов ядра индексатора. Нужны, чтобы в итоге по пакету изменений
/// отделить время ядра от времени надстройки: этапы копятся вперемешку, а
/// разложить их надо так же, как при полной индексации.
const CORE_STAGES: [&str; 7] = [
    "разбор файлов",
    "запись в базу",
    "удаление исчезнувших",
    "сжатие содержимого",
    // Эти три даёт полный проход — им обрабатывается большая пачка изменений.
    "обход дерева и отбор файлов",
    "индексы и полнотекстовый поиск",
    "дозаполнение содержимого",
];

/// Исход применения одного события файловой системы.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyOutcome {
    /// Событие применено: индекс в этом месте догнал диск.
    Applied,
    /// Применить не удалось, и повтор ничего не изменит: файл не разобран
    /// парсером.
    Failed,
    /// Файл не прочитан, потому что его держит другой процесс. На выгрузке
    /// конфигурации 1С это обычное дело: наблюдатель успевает дёрнуть файл,
    /// пока выгрузка его ещё пишет. Сюда же — отказ записи в базу (нет места,
    /// ошибка диска): прежняя запись файла цела. Причина временная — событие
    /// стоит повторить.
    Busy,
}

impl ApplyOutcome {
    /// Худший из двух исходов: `Failed` перевешивает `Busy`, `Busy` — `Applied`.
    /// Нужен обходу каталога, где исход складывается из многих файлов.
    fn worse(self, other: Self) -> Self {
        match (self, other) {
            (Self::Failed, _) | (_, Self::Failed) => Self::Failed,
            (Self::Busy, _) | (_, Self::Busy) => Self::Busy,
            _ => Self::Applied,
        }
    }
}

/// Имя каталога исключено из обхода — то же правило, что у обхода дерева в ядре
/// (`IndexConfig::is_excluded_dir`): встроенный `EXCLUDE_DIRS` плюс
/// пользовательские `exclude_dirs` из `.code-index/config.json`.
fn dir_name_excluded(name: &str, exclude_dirs: &[String]) -> bool {
    crate::indexer::file_types::EXCLUDE_DIRS.contains(&name)
        || exclude_dirs.iter().any(|d| d == name)
}

/// Лежит ли каталог внутри исключённого: исключённым считается он сам либо
/// любой его компонент пути относительно `root`. Нужно для событий на папку —
/// иначе пользовательский `exclude_dirs` обходился бы через них.
fn dir_path_excluded(root: &Path, dir: &Path, exclude_dirs: &[String]) -> bool {
    let rel = dir.strip_prefix(root).unwrap_or(dir);
    rel.components().any(|c| match c {
        std::path::Component::Normal(name) => {
            dir_name_excluded(&name.to_string_lossy(), exclude_dirs)
        }
        _ => false,
    })
}

/// Убрать из индекса запись файла, который остался на диске, но индексироваться
/// больше не может: вырос сверх лимита или стал двоичным.
fn drop_indexed_text(storage: &Storage, root: &Path, rel_path: &str, why: &str) -> ApplyOutcome {
    let result = storage.get_file_by_path(rel_path).and_then(|file| {
        if let Some(id) = file.and_then(|file| file.id) {
            crate::indexer::with_file_savepoint(storage, || storage.delete_file(id))?;
        }
        Ok(())
    });
    match result {
        Ok(()) => ApplyOutcome::Applied,
        Err(error) => {
            tracing::warn!(
                "[{}] удаление из индекса файла {} {}: {}",
                root.display(),
                why,
                rel_path,
                error
            );
            ApplyOutcome::Busy
        }
    }
}

/// Файл прочитан, но база его не приняла: прежняя запись цела (`with_file_savepoint`),
/// событие уходит на повтор. Без повтора файл оставался прежним до своей следующей
/// правки или перезапуска, а папка после чужой правки снова была `ready`.
fn unwritten(root: &Path, rel_path: &str, error: &anyhow::Error) -> ApplyOutcome {
    tracing::debug!("[{}] запись {}: {:#}", root.display(), rel_path, error);
    ApplyOutcome::Busy
}

/// Обработать одно событие файловой системы: пересчитать хеш, записать/удалить в БД.
///
/// И `Failed`, и `Busy` означают, что индекс в этом месте остался на прежнем
/// срезе: вызывающий считает такие случаи и не выдаёт по батчу статус «готово» —
/// оно было бы ложным. Разница между ними только в том, есть ли смысл повторять.
///
/// Исчезнувший файл (NotFound) ошибкой НЕ считается — это штатный ход
/// atomic-save через `.tmp` → rename, иначе каждое сохранение из редактора
/// помечало бы папку сбойной.
fn apply_event(storage: &mut Storage, event: &FileEvent, ctx: &ApplyContext<'_>) -> ApplyOutcome {
    let root = ctx.root;
    let registry = ctx.registry;
    let max_code_file_size = ctx.max_code_file_size;
    let max_file_size = ctx.max_file_size;
    let repo_language = ctx.repo_language;
    let extra_text_extensions = ctx.extra_text_extensions;
    let exclude_dirs = ctx.exclude_dirs;
    match event {
        FileEvent::Modified(abs) | FileEvent::Created(abs) => {
            // Событие на существующем каталоге = папку создали или переименовали.
            // Файлы внутри своих событий не получили — раскрываем обходом, иначе
            // содержимое новой папки не попадёт в индекс до перезапуска демона.
            let kind = crate::watcher::entry_kind_in_root(root, abs);
            // Ссылку полный обход не индексирует (issue #113): по ней не читаем
            // и не раскрываем, а прежнюю запись по этому пути убираем.
            if kind == crate::watcher::EntryKind::Link {
                return apply_event(storage, &FileEvent::Deleted(abs.clone()), ctx);
            }
            if kind == crate::watcher::EntryKind::Unknown {
                return ApplyOutcome::Busy;
            }
            if kind == crate::watcher::EntryKind::Dir {
                // Папка, которая сама исключена (или лежит внутри исключённой),
                // не раскрывается: иначе пользовательский `exclude_dirs`
                // обходился бы событиями демона.
                if dir_path_excluded(root, abs, exclude_dirs) {
                    return ApplyOutcome::Applied;
                }
                return apply_dir_scan(storage, abs, ctx);
            }

            // Правило приёма — ровно то же, что у обхода дерева: текстовый файл
            // крупнее `max_file_size` в индекс не берём. Проверяем ДО чтения:
            // иначе файл сначала целиком читается в память ради хеша, и только
            // потом выяснялось бы, что индексировать его нельзя.
            //
            // Категория здесь считается по имени файла — двоичность по
            // содержимому выясняется ниже, при чтении, и на решение о размере
            // не влияет: двоичный файл всё равно не попадёт в индекс.
            if let Ok(meta) = std::fs::metadata(abs) {
                let by_name = categorize_file_in_repo(abs, repo_language, extra_text_extensions);
                if !crate::indexer::file_types::size_allowed(
                    abs,
                    &by_name,
                    meta.len(),
                    max_file_size,
                ) {
                    let rel_path = abs
                        .strip_prefix(root)
                        .unwrap_or(abs)
                        .to_string_lossy()
                        .replace('\\', "/");
                    // Убираем старый текст вместе с его токенами FTS.
                    // Исходный файл остаётся доступен надстройке.
                    return drop_indexed_text(storage, root, &rel_path, "сверх лимита");
                }
            }

            let (content, hash, is_binary) = match hasher::file_hash(abs) {
                Ok(triple) => triple,
                Err(e) => {
                    // Частый случай: atomic-save через .tmp → rename. Watcher увидел
                    // событие на .tmp, но к моменту хэширования файл уже переименован.
                    // NotFound — не ошибка, тихо игнорируем.
                    if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
                        if io_err.kind() == std::io::ErrorKind::NotFound {
                            return ApplyOutcome::Applied;
                        }
                    }
                    // Пофайловые сбои — на уровне отладки: на сломанной выгрузке
                    // их тысячи, и в обычном журнале они топят всё остальное.
                    // Сводку по пакету даёт `batch_outcome`.
                    tracing::debug!("[{}] не прочитан {}: {}", root.display(), abs.display(), e);
                    // Помешало не содержимое файла, а обстоятельства: единственный
                    // источник ошибки здесь — чтение с диска, и почти всегда это
                    // чужой процесс, держащий файл (выгрузка конфигурации ещё
                    // идёт). Просим повтора; на устойчивой причине (нет прав)
                    // повторы кончатся по счётчику, и файл уйдёт в журнал по имени.
                    return ApplyOutcome::Busy;
                }
            };

            let meta = std::fs::metadata(abs).ok();
            let mtime = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            let file_size = meta.as_ref().map(|m| m.len() as i64);

            let rel_path = abs
                .strip_prefix(root)
                .unwrap_or(abs)
                .to_string_lossy()
                .replace('\\', "/");

            // Двоичный контент (EDT-защищённый модуль — .bsl с двоичным образом)
            // трактуем как Binary: не парсим, как и обычные бинарные файлы.
            let category = if is_binary {
                FileCategory::Binary
            } else {
                categorize_file_in_repo(abs, repo_language, extra_text_extensions)
            };
            // Исход применения события. Ошибка записи не должна молча
            // превращаться в «готово» на уровне батча — см. run_worker.
            let mut ok = true;
            match category {
                FileCategory::Code(language) => {
                    let ext = crate::indexer::form_bin::parser_extension(abs);
                    if let Some(parser) = registry.get_parser(&ext) {
                        let parse_started = std::time::Instant::now();
                        let parsed = parser.parse_guarded(&content, &rel_path);
                        crate::logging::stage_add("разбор файлов", parse_started.elapsed());
                        let write_started = std::time::Instant::now();
                        match parsed {
                            Ok(pr) => {
                                let indexer = Indexer::with_config(
                                    storage,
                                    IndexConfig {
                                        max_code_file_size_bytes: max_code_file_size,
                                        ..IndexConfig::default()
                                    },
                                );
                                // v0.7.1: для html (и других dual-indexed языков) дополнительно пишем
                                // raw-content в text_files — чтобы search_text/grep_text/read_file
                                // продолжали работать как для обычного text-файла.
                                let text_for_fts =
                                    if crate::indexer::file_types::is_dual_indexed_language(
                                        &language,
                                    ) {
                                        Some(content.as_str())
                                    } else {
                                        None
                                    };
                                if let Err(e) = indexer.write_code_to_db(CodeWriteParams {
                                    rel_path: &rel_path,
                                    content_hash: &hash,
                                    language: &language,
                                    lines_total: pr.lines_total,
                                    parse_result: pr,
                                    skip_delete: false,
                                    mtime,
                                    file_size,
                                    text_for_fts,
                                    content: ContentInput::Raw(content.as_str()),
                                    marks: FileMarks::of(&content, &language),
                                }) {
                                    return unwritten(root, &rel_path, &e);
                                }
                            }
                            Err(e) => {
                                tracing::debug!("[{}] разбор {}: {}", root.display(), rel_path, e);
                                ok = false;
                            }
                        }
                        crate::logging::stage_add("запись в базу", write_started.elapsed());
                    }
                }
                FileCategory::Text => {
                    let text_started = std::time::Instant::now();
                    // Попробуем XML 1С — если есть BSL-блоки, пишем как код.
                    let ext = abs.extension().and_then(|e| e.to_str()).unwrap_or("");
                    let indexed_as_code = if ext == "xml" {
                        let xml_parser = crate::parser::xml_1c::Xml1CParser;
                        if let Ok(pr) = xml_parser.parse(&content, &rel_path) {
                            if !pr.functions.is_empty()
                                || !pr.classes.is_empty()
                                || !pr.variables.is_empty()
                            {
                                let indexer = Indexer::with_config(
                                    storage,
                                    IndexConfig {
                                        max_code_file_size_bytes: max_code_file_size,
                                        ..IndexConfig::default()
                                    },
                                );
                                // Отказ записи — не повод считать описание простым
                                // текстом: структура пропала бы до следующей правки.
                                if let Err(e) = indexer.write_code_to_db(CodeWriteParams {
                                    rel_path: &rel_path,
                                    content_hash: &hash,
                                    language: "xml_1c",
                                    lines_total: pr.lines_total,
                                    parse_result: pr,
                                    skip_delete: false,
                                    mtime,
                                    file_size,
                                    text_for_fts: None,
                                    content: ContentInput::Raw(content.as_str()),
                                    marks: FileMarks::of(&content, "xml_1c"),
                                }) {
                                    return unwritten(root, &rel_path, &e);
                                }
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !indexed_as_code {
                        let tr = TextParser::parse_owned(content);
                        let indexer = Indexer::new(storage);
                        if let Err(e) = indexer.write_text_to_db(TextWriteParams {
                            rel_path: &rel_path,
                            content_hash: &hash,
                            lines_total: tr.lines_total,
                            content: &tr.content,
                            skip_delete: false,
                            mtime,
                            file_size,
                        }) {
                            return unwritten(root, &rel_path, &e);
                        }
                    }
                    crate::logging::stage_add("запись в базу", text_started.elapsed());
                }
                // Файл был текстовым, а стал двоичным: прежний текст не должен
                // оставаться в поиске (issue #195).
                FileCategory::Binary => {
                    return drop_indexed_text(storage, root, &rel_path, "с двоичным содержимым");
                }
            }
            if ok {
                ApplyOutcome::Applied
            } else {
                ApplyOutcome::Failed
            }
        }
        // Сверку всего дерева выполняет полный проход (`process_batch`).
        FileEvent::Rescan(..) => ApplyOutcome::Applied,
        FileEvent::Deleted(abs) => {
            let delete_started = std::time::Instant::now();
            let rel_path = abs
                .strip_prefix(root)
                .unwrap_or(abs)
                .to_string_lossy()
                .replace('\\', "/");
            let mut ok = true;
            if let Ok(Some(file)) = storage.get_file_by_path(&rel_path) {
                if let Some(id) = file.id {
                    // Провал удаления оставляет файл фантомом в выдаче —
                    // это расхождение индекса с диском, а не мелочь для тишины.
                    if let Err(e) = storage.delete_file(id) {
                        tracing::debug!(
                            "[{}] удаление из индекса {}: {}",
                            root.display(),
                            rel_path,
                            e
                        );
                        ok = false;
                    }
                }
            } else {
                // Точной записи нет — значит исчез КАТАЛОГ: при переименовании
                // папки ОС шлёт одно событие на неё саму, файлы внутри своих
                // событий не получают. Без этого прохода они остались бы
                // фантомами в выдаче до полной переиндексации.
                match storage.delete_files_under_prefix(&rel_path) {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(
                        "[{}] каталог {} исчез — удалено файлов из индекса: {}",
                        root.display(),
                        rel_path,
                        n
                    ),
                    Err(e) => {
                        tracing::warn!(
                            "[{}] удаление файлов исчезнувшего каталога {}: {}",
                            root.display(),
                            rel_path,
                            e
                        );
                        ok = false;
                    }
                }
            }
            crate::logging::stage_add("удаление исчезнувших", delete_started.elapsed());
            if ok {
                ApplyOutcome::Applied
            } else {
                ApplyOutcome::Busy
            }
        }
    }
}

/// Раскрыть каталог: применить «файл создан» к каждому файлу внутри, рекурсивно.
///
/// Вызывается, когда событие пришло на существующий каталог — так ОС сообщает о
/// созданной или переименованной папке, не присылая событий на файлы внутри.
///
/// Исключённые каталоги (`.git`, `.code-index` и прочие из `EXCLUDE_DIRS`)
/// пропускаем: без этого демон поймал бы собственные записи WAL и ушёл в петлю
/// переиндексации.
///
/// Возвращает худший исход по файлам внутри: `Failed`, если хоть один не
/// применён насовсем, иначе `Busy`, если хоть один занят и ждёт повтора,
/// иначе `Applied`.
fn apply_dir_scan(storage: &mut Storage, dir: &Path, ctx: &ApplyContext<'_>) -> ApplyOutcome {
    let root = ctx.root;
    let exclude_dirs = ctx.exclude_dirs;
    match crate::watcher::entry_kind_in_root(root, dir) {
        crate::watcher::EntryKind::Dir => {}
        crate::watcher::EntryKind::Unknown => return ApplyOutcome::Busy,
        _ => return ApplyOutcome::Applied,
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            // Каталог мог исчезнуть между событием и обходом — это гонка, а не
            // поломка индекса: сообщение о его удалении придёт своим событием.
            if e.kind() == std::io::ErrorKind::NotFound {
                return ApplyOutcome::Applied;
            }
            tracing::debug!(
                "[{}] обход каталога {}: {}",
                root.display(),
                dir.display(),
                e
            );
            // Причина та же, что у занятого файла, и лечится тем же повтором.
            return ApplyOutcome::Busy;
        }
    };

    let mut worst = ApplyOutcome::Applied;
    for entry in entries.flatten() {
        let path = entry.path();
        // Тип записи без перехода по ссылкам — как у полного обхода
        // (issue #113): ссылки и точки повторной обработки не раскрываются,
        // поэтому и петля по ссылке на предка невозможна.
        let kind = crate::watcher::entry_kind(&path);
        if kind == crate::watcher::EntryKind::Dir {
            let excluded = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| dir_name_excluded(n, exclude_dirs))
                .unwrap_or(false);
            if excluded {
                continue;
            }
            worst = worst.worse(apply_dir_scan(storage, &path, ctx));
        } else if kind == crate::watcher::EntryKind::File {
            worst = worst.worse(apply_event(storage, &FileEvent::Created(path.clone()), ctx));
        }
    }
    worst
}

#[cfg(test)]
mod index_lock_tests {
    use super::*;

    /// Воркер не трогает базу, пока `index.lock` держит другой писатель, и
    /// продолжает, как только место освобождается.
    #[test]
    fn worker_waits_for_foreign_writer_then_proceeds() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_dir = tmp.path().join(".code-index");
        std::fs::create_dir_all(&db_dir).unwrap();
        let foreign = lock::acquire_at(db_dir.join("index.lock"), "Индексация пути").unwrap();
        let state = DaemonState::new();
        let (tx, _) = tokio::sync::broadcast::channel::<()>(4);
        let mut rx = tx.subscribe();
        let stop = Arc::new(AtomicBool::new(false));
        let root = tmp.path().to_path_buf();
        let dir = db_dir.clone();
        let handle = std::thread::spawn(move || {
            acquire_index_lock(&state, &root, &dir, &mut rx, &stop).is_some()
        });
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(!handle.is_finished(), "воркер обязан ждать чужого писателя");
        drop(foreign);
        assert!(handle.join().unwrap());
    }

    /// Остановка во время ожидания завершает воркер без захвата.
    #[test]
    fn stop_while_waiting_returns_none() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_dir = tmp.path().join(".code-index");
        std::fs::create_dir_all(&db_dir).unwrap();
        let _foreign = lock::acquire_at(db_dir.join("index.lock"), "Индексация пути").unwrap();
        let state = DaemonState::new();
        let (tx, _) = tokio::sync::broadcast::channel::<()>(4);
        let mut rx = tx.subscribe();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let root = tmp.path().to_path_buf();
        let dir = db_dir.clone();
        let handle = std::thread::spawn(move || {
            acquire_index_lock(&state, &root, &dir, &mut rx, &stop2).is_none()
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        stop.store(true, Ordering::Release);
        assert!(handle.join().unwrap());
    }

    /// Issue #130: не прочитанные проходом пути становятся событиями повтора,
    /// корень — событием по самому корню, дубли схлопываются.
    #[test]
    fn pass_errors_become_bounded_retries() {
        let root = Path::new("C:/repo");
        let mut result = crate::indexer::IndexResult {
            files_scanned: 0,
            files_indexed: 0,
            files_skipped: 0,
            files_not_indexable: 0,
            files_deleted: 0,
            errors: vec![("Sub".into(), "отказано в доступе".into())],
            unreadable_paths: vec!["Sub".into(), "Sub".into(), "a.bsl".into()],
            elapsed_ms: 0,
            changed_paths: Vec::new(),
            deleted_paths: Vec::new(),
            paths_overflow: false,
            full_rebuild: false,
        };
        let events = report_pass_errors(root, &result);
        assert!(events.iter().all(|e| matches!(e, FileEvent::Modified(_))));
        assert_eq!(
            events
                .iter()
                .map(|e| event_path(e).clone())
                .collect::<Vec<_>>(),
            vec![root.join("Sub"), root.join("a.bsl")]
        );
        let mut retries = std::collections::HashMap::new();
        note_busy_retries(&mut retries, &[], events, std::time::Instant::now(), root);
        assert_eq!(retries.len(), 2);
        result.unreadable_paths = vec![String::new()];
        let events = report_pass_errors(root, &result);
        assert_eq!(
            events
                .iter()
                .map(|e| event_path(e).clone())
                .collect::<Vec<_>>(),
            vec![root.to_path_buf()]
        );
    }

    /// Независимые корни не блокируют друг друга.
    #[test]
    fn independent_roots_do_not_block() {
        let a = tempfile::TempDir::new().unwrap();
        let b = tempfile::TempDir::new().unwrap();
        let _la = lock::acquire_at(a.path().join("index.lock"), "Индексация пути").unwrap();
        let lb = lock::acquire_at(b.path().join("index.lock"), "Индексация пути");
        assert!(lb.is_ok());
    }

    /// У языка без своей надстройки отметка завершённости возвращается после
    /// прохода: иначе `get_callers`, `find_path`, `get_call_tree` и инструменты
    /// расширения вечно отвечали бы `indexing`.
    #[tokio::test(flavor = "multi_thread")]
    async fn язык_без_надстройки_не_оставляет_слой_незавершённым() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.py"), "def f(): pass\n").unwrap();
        // В памяти: у базы на диске `Ready` ставится до надстройки, и остановка
        // ниже могла бы её опередить.
        std::fs::create_dir(tmp.path().join(".code-index")).unwrap();
        std::fs::write(
            tmp.path().join(".code-index/config.json"),
            r#"{"storage_mode":"memory"}"#,
        )
        .unwrap();
        let mut entry = crate::daemon_core::config::parse_str(&format!(
            "[[paths]]\npath = '{}'\n",
            tmp.path().display()
        ))
        .unwrap()
        .paths
        .remove(0);
        entry.language = Some("python".to_string());
        let mut registry = ProcessorRegistry::new();
        registry.register(Arc::new(
            crate::extension::StandardLanguageProcessor::python(),
        ));
        let cfg = crate::daemon_core::config::DaemonFileConfig::default();
        let state = DaemonState::new();
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let stop = Arc::new(AtomicBool::new(false));

        let handle = {
            let (state, stop) = (state.clone(), stop.clone());
            tokio::task::spawn_blocking(move || {
                run_worker(
                    entry,
                    state,
                    shutdown_tx.subscribe(),
                    stop,
                    WorkerOptions {
                        initial_limiter: None,
                        indexer_section: cfg.indexer,
                        processor_registry: Some(Arc::new(registry)),
                        cache_client: None,
                    },
                );
            })
        };
        let root = tmp.path().canonicalize().unwrap();
        for _ in 0..600 {
            if state
                .get(&root)
                .await
                .is_some_and(|runtime| runtime.status == PathStatus::Ready)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        stop.store(true, Ordering::Release);
        tokio::time::timeout(std::time::Duration::from_secs(30), handle)
            .await
            .expect("воркер не остановился")
            .unwrap();

        let storage = Storage::open_file(&root.join(".code-index/index.db")).unwrap();
        assert!(storage.get_file_by_path("a.py").unwrap().is_some());
        assert_eq!(
            storage.extras_build_complete_state().unwrap(),
            Some(true),
            "слой надстройки остался незавершённым"
        );
    }

    /// Повреждённая база откладывается, исправная и пустая остаются на месте (#231).
    #[test]
    fn damaged_base_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.db");
        set_aside_damaged_base(&db).unwrap();
        drop(Storage::open_file(&db).unwrap());
        set_aside_damaged_base(&db).unwrap();
        assert!(db.exists());

        let whole = std::fs::read(&db).unwrap();
        for tail in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(dir.path().join(format!("index.db{tail}")));
        }
        std::fs::write(&db, &whole[..8192]).unwrap();
        set_aside_damaged_base(&db).unwrap();
        assert!(!db.exists());
        assert!(dir.path().join("index.db.damaged").exists());
    }
}
