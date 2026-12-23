/// Модуль файлового наблюдателя — отслеживает изменения в проекте
use globset::{Glob, GlobSet, GlobSetBuilder};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Событие относится к одному из конфигурационных файлов и может менять его
/// содержимое. События чтения отбрасываются: на Linux они иначе зацикливают
/// watcher на собственном перечитывании конфига.
pub(crate) fn is_config_change(
    kind: &notify::EventKind,
    paths: &[PathBuf],
    targets: &[PathBuf],
) -> bool {
    !matches!(kind, notify::EventKind::Access(_))
        && paths
            .iter()
            .any(|path| targets.iter().any(|target| path == target))
}

/// Событие файловой системы
#[derive(Debug, Clone)]
pub enum FileEvent {
    /// Файл создан
    Created(PathBuf),
    /// Файл изменён
    Modified(PathBuf),
    /// Файл удалён
    Deleted(PathBuf),
    /// Наблюдатель мог потерять события (переполнение очереди ОС, ошибка
    /// notify). Путь — корень репозитория, строка — причина для журнала.
    /// Обработчик отвечает догоняющей сверкой всего дерева (issue #112).
    Rescan(PathBuf, String),
}

/// Вид записи каталога без перехода по ссылкам (issue #113).
///
/// Полный обход (`WalkDir` без `follow_links`) берёт тип записи из
/// `symlink_metadata`: ссылка не считается ни файлом, ни каталогом и в индекс
/// не попадает. Инкрементальная ветка обязана отвечать так же, иначе событие
/// по ссылке или точке повторной обработки раскрывало бы то, что полный
/// обход пропускает.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    File,
    Dir,
    /// Символьная ссылка или точка повторной обработки, которую стандартная
    /// библиотека считает ссылкой (на Windows — в том числе junction), а также
    /// иной тип записи, который полный обход не берёт.
    Link,
    /// Пути нет (`NotFound`).
    Missing,
    /// Метаданные не прочитались по иной причине (доступ, занятость):
    /// файл, скорее всего, жив.
    Unknown,
}

/// Классификация по уже прочитанным метаданным. Отдельно от чтения ради
/// модульного теста с подставными значениями: ссылок в тестах не создаём.
pub(crate) fn entry_kind_from(meta: std::io::Result<(bool, bool, bool)>) -> EntryKind {
    match meta {
        Ok((true, _, _)) => EntryKind::Link,
        Ok((false, true, _)) => EntryKind::Dir,
        Ok((false, false, true)) => EntryKind::File,
        Ok(_) => EntryKind::Link,
        Err(e) if is_real_deletion(Some(&e)) => EntryKind::Missing,
        Err(_) => EntryKind::Unknown,
    }
}

/// Вид записи по пути: `(is_symlink, is_dir, is_file)` из `symlink_metadata`.
pub(crate) fn entry_kind(path: &Path) -> EntryKind {
    entry_kind_from(std::fs::symlink_metadata(path).map(|m| {
        let t = m.file_type();
        (
            crate::indexer::file_types::is_link_or_reparse(&m),
            t.is_dir(),
            t.is_file(),
        )
    }))
}

pub(crate) fn entry_kind_in_root(root: &Path, path: &Path) -> EntryKind {
    let Ok(relative) = path.strip_prefix(root) else {
        return EntryKind::Link;
    };
    let mut path = root.to_path_buf();
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let std::path::Component::Normal(name) = part else {
            return EntryKind::Link;
        };
        path.push(name);
        let kind = entry_kind(&path);
        if parts.peek().is_none() {
            return kind;
        }
        match kind {
            EntryKind::Dir => {}
            EntryKind::File | EntryKind::Missing => return EntryKind::Missing,
            EntryKind::Link | EntryKind::Unknown => return kind,
        }
    }
    EntryKind::Dir
}

/// Есть ли в родительском каталоге запись ровно с таким именем, с учётом
/// регистра. На нечувствительной к регистру ФС старое имя после смены
/// только регистра продолжает открываться, и без этой сверки событие
/// переименования «откуда» выглядело бы правкой живого файла (issue #116).
/// Каталог не читается — отвечаем «да», как раньше.
pub(crate) fn name_present_exactly(path: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return true;
    };
    match std::fs::read_dir(parent) {
        Ok(entries) => entries.flatten().any(|e| e.file_name() == name),
        Err(_) => true,
    }
}

/// Конфигурация watcher
pub struct WatcherConfig {
    /// Задержка debounce в миллисекундах (по умолчанию 1500 мс)
    pub debounce_ms: u64,
    /// Окно одиночной правки в миллисекундах (по умолчанию 50 мс).
    /// 0 — одиночный режим выключен, всегда пауза `debounce_ms`.
    pub quick_window_ms: u64,
    /// Максимальное время ожидания батча в миллисекундах (по умолчанию 2000 мс)
    pub batch_ms: u64,
    /// Дополнительные директории для исключения
    pub exclude_dirs: Vec<String>,
    /// Glob-паттерны имён файлов для исключения (например "*.tmp.*", "*.bak")
    pub exclude_file_patterns: Vec<String>,
    /// Преобладающий язык репозитория — нужен категоризации (`.h` в C++-проекте).
    pub repo_language: Option<String>,
    /// Дополнительные текстовые расширения из настроек проекта.
    pub extra_text_extensions: Vec<String>,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            debounce_ms: 1500,
            quick_window_ms: 50,
            batch_ms: 2000,
            exclude_dirs: vec![],
            exclude_file_patterns: vec![],
            repo_language: None,
            extra_text_extensions: vec![],
        }
    }
}

fn build_file_matcher(patterns: &[String]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        if let Ok(g) = Glob::new(pat) {
            builder.add(g);
        } else {
            eprintln!("[watcher] некорректный exclude_file_pattern '{}'", pat);
        }
    }
    builder.build().unwrap_or_else(|_| GlobSet::empty())
}

/// Классифицировать notify-событие в `FileEvent`.
///
/// Каталоги игнорируются (`None` — индексируем только файлы). `Create`/`Modify`
/// на пути, которого уже нет на диске, трактуются как `Deleted`: при
/// переименовании файла в новое имя notify присылает на старое имя
/// `Modify(Name(RenameMode::From))` уже после того, как путь исчез. Без этого
/// строка старого имени осталась бы фантомом в индексе до полного reindex.
/// Настоящее ли это удаление, если путь не виден как файл.
///
/// `None` — метаданные прочитались, путь на месте (обычная проверка не увидела
/// его из-за гонки). `NotFound` — файла действительно нет. Прочие ошибки
/// (доступ запрещён, файл занят другим процессом, том отвалился) означают, что
/// файл, скорее всего, жив: считать их удалением — значит выбросить живую
/// запись из индекса, а нового события не придёт, и вернётся она лишь при
/// полном проходе (S-5). Фантомная запись, наоборот, уходит при ближайшем
/// полном проходе, поэтому в спорном случае выбираем её.
///
/// Вынесено отдельной функцией ради модульного теста: реальную временную
/// недоступность (проверка антивирусом, момент перемещения) в тесте не
/// воспроизвести.
///
/// Видна всему крейту: тем же вопросом задаётся ветка очистки индекса
/// (`cli::cmd_clean`), и ответ обязан быть одинаковым — иначе одна часть
/// программы бережёт живую запись, а другая её выбрасывает.
pub(crate) fn is_real_deletion(err: Option<&std::io::Error>) -> bool {
    match err {
        None => false,
        Some(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// `rename_from` — событие сообщает старое имя переименованного пути.
#[cfg(test)]
fn classify_event(kind: &notify::EventKind, path: &Path, rename_from: bool) -> Option<FileEvent> {
    classify_kind(kind, entry_kind(path), path, || {
        !rename_from || name_present_exactly(path)
    })
}

/// Ядро классификации: вид записи уже известен, точное имя проверяется
/// лениво и только для старого имени переименования.
fn classify_kind(
    kind: &notify::EventKind,
    entry: EntryKind,
    path: &Path,
    present_exactly: impl FnOnce() -> bool,
) -> Option<FileEvent> {
    use notify::EventKind as K;
    let path_buf = path.to_path_buf();
    if matches!(kind, K::Remove(_)) {
        return Some(FileEvent::Deleted(path_buf));
    }
    if !matches!(kind, K::Create(_) | K::Modify(_)) {
        return None;
    }
    // Старое имя переименования, которое на диске уже другое (смена только
    // регистра): это удаление старого ключа, новое имя придёт своим событием.
    let entry = match entry {
        EntryKind::File | EntryKind::Dir => {
            if present_exactly() {
                entry
            } else {
                EntryKind::Missing
            }
        }
        other => other,
    };
    match entry {
        // Каталог на месте. Обычные события на папке (запись внутрь)
        // пропускаем — файлы пришлют свои события сами. НО создание и
        // переименование каталога ОС отдаёт ОДНИМ событием на саму папку, без
        // событий на файлы внутри. Такой каталог надо раскрыть обходом, иначе
        // его содержимое не попадёт в индекс до перезапуска демона.
        EntryKind::Dir => match kind {
            K::Create(_) | K::Modify(notify::event::ModifyKind::Name(_)) => {
                Some(FileEvent::Created(path_buf))
            }
            _ => None,
        },
        EntryKind::File => match kind {
            K::Create(_) => Some(FileEvent::Created(path_buf)),
            _ => Some(FileEvent::Modified(path_buf)),
        },
        // Ссылку полный обход не индексирует; прежняя запись по этому пути
        // должна уйти так же, как при полном обходе.
        EntryKind::Link | EntryKind::Missing => Some(FileEvent::Deleted(path_buf)),
        // Удалением считаем ТОЛЬКО явное отсутствие: временная недоступность
        // (проверка антивирусом, файл занят другим процессом) не повод
        // выбросить живой файл из индекса (S-5).
        EntryKind::Unknown => Some(FileEvent::Modified(path_buf)),
    }
}

/// Может ли событие по этому пути вообще что-то изменить в индексе.
///
/// Наблюдатель раньше отсеивал только исключённые каталоги и образцы имён, а
/// категорию файла не смотрел. В итоге рабочие файлы соседних процессов —
/// журнал приложения, база очереди и её служебный журнал — будили демон
/// каждые пару секунд: он открывал транзакцию, обновлял надстройку, схлопывал
/// журнал WAL и писал три строки в свой журнал. Работы ноль: такие файлы в
/// индекс не попадают. Замер на рабочей установке: 3 051 пакет из 3 093 —
/// пустые, 77 % строк журнала — их след, и полезное вытеснялось ротацией.
///
/// Пропускаем дальше:
/// * каталоги — по ним раскрывается содержимое созданной или переименованной
///   папки;
/// * исчезнувшие пути и ссылки — исчезнуть мог каталог, в том числе с точкой
///   в имени (`Обработка.v2`), а по расширению его не отличить от файла
///   (issue #116); ссылка могла заменить проиндексированный файл;
/// * пути без расширения — это может быть удалённый каталог, отличить его от
///   файла после удаления уже нельзя;
/// * файлы, которые категоризация считает кодом или текстом.
///
/// Отсеиваем только то, что заведомо не индексируется: файл с расширением,
/// признанный двоичным (с учётом языка репозитория и дополнительных текстовых
/// расширений из настроек).
pub fn event_can_change_index(
    path: &Path,
    repo_language: Option<&str>,
    extra_text: &[String],
) -> bool {
    eligible_event_kind(entry_kind(path), path, repo_language, extra_text)
}

fn eligible_event_kind(
    kind: EntryKind,
    path: &Path,
    repo_language: Option<&str>,
    extra_text: &[String],
) -> bool {
    if !matches!(kind, EntryKind::File | EntryKind::Unknown) {
        return true;
    }
    if path.extension().is_none() {
        return true;
    }
    // Опись выгрузки 1С в индекс файлов не входит, но по ней надстройка ведёт
    // версии объектов и модулей.
    if repo_language == Some("bsl")
        && path.file_name().and_then(|n| n.to_str()) == Some("ConfigDumpInfo.xml")
    {
        return true;
    }
    !matches!(
        crate::indexer::file_types::categorize_file_in_repo(path, repo_language, extra_text),
        crate::indexer::file_types::FileCategory::Binary
    )
}

/// Создать watcher и вернуть receiver для событий файловой системы.
///
/// Watcher работает в фоновом потоке notify. Возвращает кортеж
/// (watcher, receiver). Watcher нужно хранить — при дропе останавливается.
pub fn create_watcher(
    root: &Path,
    config: &WatcherConfig,
) -> anyhow::Result<(RecommendedWatcher, mpsc::Receiver<FileEvent>)> {
    let (tx, rx) = mpsc::channel();
    let exclude_dirs = config.exclude_dirs.clone();
    let file_matcher = build_file_matcher(&config.exclude_file_patterns);
    let root_path = root.to_path_buf();
    let repo_language = config.repo_language.clone();
    let extra_text = config.extra_text_extensions.clone();

    // Собственное чтение дерева при сверке не должно заполнять очередь
    // наблюдателя событиями открытия и закрытия файлов.
    let mut watcher = RecommendedWatcher::new(
        move |res: Result<notify::Event, notify::Error>| {
            let event = match res {
                Ok(event) => event,
                Err(error) => {
                    // Ошибка наблюдателя означает, что часть событий могла не
                    // дойти. Молча отбрасывать её нельзя (issue #112).
                    let _ = tx.send(FileEvent::Rescan(
                        root_path.clone(),
                        format!("ошибка наблюдателя: {error}"),
                    ));
                    return;
                }
            };
            if event.need_rescan() {
                let _ = tx.send(FileEvent::Rescan(
                    root_path.clone(),
                    "ОС сообщила о потере событий (Rescan)".to_string(),
                ));
                return;
            }
            if !matches!(
                event.kind,
                notify::EventKind::Create(_)
                    | notify::EventKind::Modify(_)
                    | notify::EventKind::Remove(_)
            ) {
                return;
            }
            {
                // Переименование одним событием: первый путь — старое имя.
                let both = matches!(
                    event.kind,
                    notify::EventKind::Modify(notify::event::ModifyKind::Name(
                        notify::event::RenameMode::Both
                    ))
                );
                let from = matches!(
                    event.kind,
                    notify::EventKind::Modify(notify::event::ModifyKind::Name(
                        notify::event::RenameMode::From
                    ))
                );
                for (index, path) in event.paths.iter().enumerate() {
                    // Вычисляем относительный путь для проверки исключений
                    let rel = path.strip_prefix(&root_path).unwrap_or(path);

                    // Проверяем, не попадает ли файл в исключённую директорию
                    let is_excluded = rel.components().any(|c| {
                        let s = c.as_os_str().to_string_lossy();
                        exclude_dirs.contains(&s.to_string())
                            || crate::indexer::file_types::EXCLUDE_DIRS.contains(&s.as_ref())
                    });
                    if is_excluded {
                        continue;
                    }

                    // Проверяем exclude_file_patterns по имени файла
                    if let Some(fname) = path.file_name().and_then(|f| f.to_str()) {
                        if file_matcher.is_match(fname) {
                            continue;
                        }
                    }

                    // Файл заведомо не попадёт в индекс — будить обработку
                    // пакета незачем.
                    let kind = entry_kind_in_root(&root_path, path);
                    if !eligible_event_kind(kind, path, repo_language.as_deref(), &extra_text) {
                        continue;
                    }

                    let rename_from = from || (both && index == 0);
                    let file_event = match classify_kind(&event.kind, kind, path, || {
                        !rename_from || name_present_exactly(path)
                    }) {
                        Some(ev) => ev,
                        None => continue,
                    };

                    let _ = tx.send(file_event);
                }
            }
        },
        notify::Config::default().with_event_kinds(notify::EventKindMask::CORE),
    )?;

    watcher.watch(root, RecursiveMode::Recursive)?;

    Ok((watcher, rx))
}

/// Собрать батч событий с debounce.
///
/// Блокирует поток до первого события, затем ждёт `debounce_ms` тишины.
/// Максимальное время накопления батча ограничено `batch_ms`.
/// Возвращает дедуплицированный список событий (одно событие на файл).
pub fn collect_batch(
    rx: &mpsc::Receiver<FileEvent>,
    debounce_ms: u64,
    batch_ms: u64,
) -> Vec<FileEvent> {
    // Дедупликация: для каждого пути — только последнее событие
    let mut pending: HashMap<PathBuf, FileEvent> = HashMap::new();
    let debounce = Duration::from_millis(debounce_ms);
    let batch_timeout = Duration::from_millis(batch_ms);

    // Ждём первое событие (блокирующе)
    match rx.recv() {
        Ok(event) => {
            record_event(&mut pending, event);
        }
        Err(_) => return vec![], // канал закрыт
    }

    let batch_start = Instant::now();
    let mut last_event = Instant::now();

    // Собираем дополнительные события пока есть «тишина» < debounce_ms
    loop {
        // Прерываем если суммарное время накопления превысило batch_ms
        if batch_start.elapsed() >= batch_timeout {
            break;
        }

        let elapsed_since_last = last_event.elapsed();
        if elapsed_since_last >= debounce {
            // Тишина — батч готов
            break;
        }

        let wait = debounce.saturating_sub(elapsed_since_last);
        match rx.recv_timeout(wait) {
            Ok(event) => {
                record_event(&mut pending, event);
                last_event = Instant::now();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => break, // тишина — батч готов
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    pending.into_values().collect()
}

/// Порция изменений, собранная наблюдателем, вместе с ответом на вопрос
/// «это всё?».
///
/// Различать важно: три файла и три тысячи выглядят одинаково — просто список.
/// Отличается то, чем закончился сбор. Дождались тишины — список полон, число
/// файлов точное, сколько бы их ни было. Упёрлись в потолок времени — поток
/// событий продолжается, и в очереди осталось ещё, то есть число неполное.
/// Каким путём обрабатывать (пофайлово или полным проходом), решают уже по
/// самому числу, но только после того, как оно стало точным.
#[derive(Debug)]
pub struct Batch {
    pub events: Vec<FileEvent>,
    /// `true` — сбор закончился тишиной, список полон.
    pub settled: bool,
}

/// Вспомогательная функция: извлечь путь из события
pub(crate) fn event_path(event: &FileEvent) -> &PathBuf {
    match event {
        FileEvent::Created(p)
        | FileEvent::Modified(p)
        | FileEvent::Deleted(p)
        | FileEvent::Rescan(p, _) => p,
    }
}

/// Добавить событие и сообщить, был ли этот путь уже в пачке.
fn record_event(pending: &mut HashMap<PathBuf, FileEvent>, event: FileEvent) -> bool {
    use std::collections::hash_map::Entry;
    match pending.entry(event_path(&event).clone()) {
        Entry::Occupied(mut entry) => {
            if !matches!(entry.get(), FileEvent::Rescan(..)) {
                entry.insert(event);
            }
            true
        }
        Entry::Vacant(entry) => {
            entry.insert(event);
            false
        }
    }
}

/// Вариант `collect_batch` с idle-таймаутом: если в течение `idle_ms` не
/// приходит ни одного события — возвращается `Ok(None)`. Это позволяет
/// потребителю периодически проверять внешние флаги (например, shutdown).
///
/// Если событие пришло — дальше работает как `collect_batch`: накапливает
/// последующие события с debounce/batch лимитами и отдаёт дедуплицированный
/// список.
///
/// Режимов сбора два, и различает их `quick_ms` — окно одиночной правки:
///
/// * одиночный: после первого события ждём короткое окно `quick_ms`. Если за
///   него не пришло событие по ДРУГОМУ пути — пачка закрывается сразу, не
///   дожидаясь полной тишины `debounce_ms`. Обычная правка одного файла видна
///   почти мгновенно вместо полусекундной задержки.
/// * пакетный: как только в окне появился НОВЫЙ путь, одиночный режим уступает
///   обычному циклу — тишина `debounce_ms` и потолок `batch_ms`. Массовые
///   изменения обрабатываются как прежде.
///
/// Повторные события по тому же пути (одно сохранение файла ОС шлёт 2–3
/// события: данные, метаданные) режим не переключают — только новый путь.
/// При `quick_ms == 0`, а также когда окно не короче `debounce_ms`, одиночный
/// режим выключен и работает прежний алгоритм.
///
/// `Err` возвращается только при закрытом канале (watcher умер).
pub fn poll_batch(
    rx: &mpsc::Receiver<FileEvent>,
    idle_ms: u64,
    quick_ms: u64,
    debounce_ms: u64,
    batch_ms: u64,
) -> Result<Option<Batch>, mpsc::RecvError> {
    let mut pending: HashMap<PathBuf, FileEvent> = HashMap::new();
    let debounce = Duration::from_millis(debounce_ms);
    let batch_timeout = Duration::from_millis(batch_ms);

    // Ждём первое событие с ограничением по времени.
    match rx.recv_timeout(Duration::from_millis(idle_ms)) {
        Ok(event) => {
            record_event(&mut pending, event);
        }
        Err(mpsc::RecvTimeoutError::Timeout) => return Ok(None),
        Err(mpsc::RecvTimeoutError::Disconnected) => return Err(mpsc::RecvError),
    }

    let batch_start = Instant::now();
    let mut last_event = Instant::now();

    // Фаза окна одиночной правки. Нужна только когда включена и короче паузы
    // тишины — иначе поведение прежнее.
    if quick_ms != 0 && quick_ms < debounce_ms {
        let quick = Duration::from_millis(quick_ms);
        loop {
            // Потолок окна пачки действует и здесь: файл, который пишется без
            // перерыва (журнал внутри папки), продлевал бы окно бесконечно.
            if batch_start.elapsed() >= batch_timeout {
                return Ok(Some(Batch {
                    events: pending.into_values().collect(),
                    settled: false,
                }));
            }
            let elapsed_since_last = last_event.elapsed();
            if elapsed_since_last >= quick {
                // Тишина до конца окна — это одиночная правка, список полон.
                return Ok(Some(Batch {
                    events: pending.into_values().collect(),
                    settled: true,
                }));
            }
            let wait = quick.saturating_sub(elapsed_since_last);
            match rx.recv_timeout(wait) {
                Ok(event) => {
                    let known = record_event(&mut pending, event);
                    last_event = Instant::now();
                    if !known {
                        // Событие по новому пути — дальше обычный цикл тишины.
                        break;
                    }
                }
                // Тишина или закрытый канал — отдаём собранное сразу.
                Err(mpsc::RecvTimeoutError::Timeout)
                | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Ok(Some(Batch {
                        events: pending.into_values().collect(),
                        settled: true,
                    }));
                }
            }
        }
    }

    // Дождались тишины (список полон) или упёрлись в потолок времени
    // (поток событий продолжается, и часть изменений осталась в очереди).
    let mut settled = true;

    loop {
        if batch_start.elapsed() >= batch_timeout {
            settled = false;
            break;
        }
        let elapsed_since_last = last_event.elapsed();
        if elapsed_since_last >= debounce {
            break;
        }
        let wait = debounce.saturating_sub(elapsed_since_last);
        match rx.recv_timeout(wait) {
            Ok(event) => {
                record_event(&mut pending, event);
                last_event = Instant::now();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    Ok(Some(Batch {
        events: pending.into_values().collect(),
        settled,
    }))
}

#[cfg(test)]
mod otsev_tests {
    use super::*;
    use tempfile::TempDir;

    /// Рабочие файлы соседних процессов (журнал приложения, база очереди и её
    /// служебный журнал) в индекс не попадают — и будить обработку пакета
    /// не должны. Это они давали 98 % пустых пакетов и три четверти строк
    /// журнала на рабочей установке.
    #[test]
    fn двоичные_файлы_не_будят_обработку() {
        let tmp = TempDir::new().unwrap();
        for name in ["poller.log", "queue.db", "queue.db-journal", "photo.png"] {
            let p = tmp.path().join(name);
            std::fs::write(&p, b"x").unwrap();
            assert!(
                !event_can_change_index(&p, None, &[]),
                "{} не индексируется — событие по нему обязано отсеиваться",
                name
            );
        }
    }

    /// Всё, что действительно попадает в индекс, обязано проходить дальше.
    #[test]
    fn код_и_текст_проходят_дальше() {
        let tmp = TempDir::new().unwrap();
        for name in ["Module.bsl", "main.rs", "readme.md", "Configuration.xml"] {
            let p = tmp.path().join(name);
            std::fs::write(&p, b"x").unwrap();
            assert!(
                event_can_change_index(&p, None, &[]),
                "{} индексируется — событие по нему нельзя терять",
                name
            );
        }
    }

    /// Каталог и путь без расширения проходят всегда: по каталогу
    /// раскрывается содержимое, а удалённый каталог от файла уже не отличить.
    #[test]
    fn каталоги_и_пути_без_расширения_проходят() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("Ext");
        std::fs::create_dir(&dir).unwrap();
        assert!(event_can_change_index(&dir, None, &[]));

        // Путь уже удалён — на диске его нет, расширения нет.
        let ghost = tmp.path().join("УдалённыйКаталог");
        assert!(event_can_change_index(&ghost, None, &[]));
    }

    /// Расширение из настроек проекта делает файл текстовым — значит событие
    /// по нему отсеивать нельзя.
    #[test]
    fn дополнительные_расширения_снимают_отсев() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("service.log");
        std::fs::write(&p, b"x").unwrap();

        assert!(!event_can_change_index(&p, None, &[]));
        assert!(event_can_change_index(&p, None, &["log".to_string()]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// S-5: удалением считается только явное отсутствие пути. Временная
    /// недоступность (доступ запрещён, файл занят, том отвалился) — не повод
    /// выбрасывать живую запись из индекса.
    #[test]
    fn test_is_real_deletion_only_on_not_found() {
        use std::io::{Error, ErrorKind};

        assert!(!is_real_deletion(None), "путь на месте — это не удаление");
        assert!(
            is_real_deletion(Some(&Error::new(ErrorKind::NotFound, "нет такого файла"))),
            "явное отсутствие — удаление"
        );
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::TimedOut,
            ErrorKind::Interrupted,
            ErrorKind::Other,
        ] {
            assert!(
                !is_real_deletion(Some(&Error::new(kind, "временная недоступность"))),
                "{kind:?} не должен трактоваться как удаление"
            );
        }
    }

    #[test]
    fn test_classify_event_rename_from_becomes_delete() {
        use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
        use notify::EventKind;

        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("a.bsl");
        fs::write(&file, "x").unwrap();
        let missing = tmp.path().join("gone.bsl");
        let dir = tmp.path().join("sub");
        fs::create_dir_all(&dir).unwrap();

        // Существующий файл: Create → Created, Modify → Modified.
        assert!(matches!(
            classify_event(&EventKind::Create(CreateKind::File), &file, false),
            Some(FileEvent::Created(_))
        ));
        assert!(matches!(
            classify_event(&EventKind::Modify(ModifyKind::Any), &file, false),
            Some(FileEvent::Modified(_))
        ));

        // Ключевой случай: rename старого имени приходит как Modify(Name(From))
        // на уже исчезнувшем пути → должно стать Deleted (иначе фантом).
        assert!(matches!(
            classify_event(
                &EventKind::Modify(ModifyKind::Name(RenameMode::From)),
                &missing,
                true
            ),
            Some(FileEvent::Deleted(_))
        ));
        // Create на исчезнувшем пути тоже трактуется как удаление.
        assert!(matches!(
            classify_event(&EventKind::Create(CreateKind::Any), &missing, false),
            Some(FileEvent::Deleted(_))
        ));

        // Явное удаление → Deleted.
        assert!(matches!(
            classify_event(&EventKind::Remove(RemoveKind::File), &missing, false),
            Some(FileEvent::Deleted(_))
        ));

        // Каталог: создание и переименование папки ОС отдаёт одним событием на
        // саму папку, без событий на файлы внутри — раскрываем такой каталог
        // обходом (Created). Иначе его содержимое не попадёт в индекс.
        assert!(matches!(
            classify_event(&EventKind::Create(CreateKind::Folder), &dir, false),
            Some(FileEvent::Created(_))
        ));
        assert!(matches!(
            classify_event(
                &EventKind::Modify(ModifyKind::Name(RenameMode::To)),
                &dir,
                false
            ),
            Some(FileEvent::Created(_))
        ));
        // Прочие события на существующей папке игнорируем: запись внутрь неё
        // порождает собственные события на файлах.
        assert!(classify_event(&EventKind::Modify(ModifyKind::Any), &dir, false).is_none());
    }

    #[test]
    fn test_watcher_detects_file_creation() {
        let tmp = TempDir::new().unwrap();
        let config = WatcherConfig::default();
        let (_watcher, rx) = create_watcher(tmp.path(), &config).unwrap();

        // Небольшая пауза для инициализации watcher
        std::thread::sleep(Duration::from_millis(100));
        fs::write(tmp.path().join("test.py"), "def foo(): pass").unwrap();

        // Ждём события создания файла
        let event = rx.recv_timeout(Duration::from_secs(3));
        assert!(event.is_ok(), "Должно быть событие создания файла");
    }

    #[test]
    fn test_watcher_excludes_dirs() {
        let tmp = TempDir::new().unwrap();
        let git_dir = tmp.path().join(".git");
        fs::create_dir_all(&git_dir).unwrap();

        let config = WatcherConfig::default();
        let (_watcher, rx) = create_watcher(tmp.path(), &config).unwrap();

        std::thread::sleep(Duration::from_millis(100));

        // Файл в .git — НЕ должен генерировать событие (стандартная исключённая директория)
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main").unwrap();

        // Файл в корне — должен генерировать событие
        fs::write(tmp.path().join("main.py"), "print('hello')").unwrap();

        let mut events = vec![];
        // Собираем все события в течение 2 секунд
        while let Ok(e) = rx.recv_timeout(Duration::from_secs(2)) {
            events.push(e);
        }

        // Должно быть событие только для main.py, не для .git/HEAD
        let has_main = events.iter().any(|e| match e {
            FileEvent::Created(p) | FileEvent::Modified(p) => p.ends_with("main.py"),
            _ => false,
        });
        let has_git = events.iter().any(|e| match e {
            FileEvent::Created(p) | FileEvent::Modified(p) => {
                p.to_str().unwrap_or("").contains(".git")
            }
            _ => false,
        });

        assert!(has_main, "Должно быть событие для main.py");
        assert!(!has_git, "НЕ должно быть событий для .git");
    }

    #[test]
    fn test_collect_batch_deduplication() {
        let (tx, rx) = mpsc::channel();

        // Отправляем два события для одного файла — должно прийти одно
        let path = PathBuf::from("/tmp/test.py");
        tx.send(FileEvent::Created(path.clone())).unwrap();
        tx.send(FileEvent::Modified(path.clone())).unwrap();

        // Закрываем отправитель
        drop(tx);

        // Собираем с минимальным debounce
        let batch = collect_batch(&rx, 50, 200);

        // Дедупликация: одно событие на файл (последнее — Modified)
        assert_eq!(batch.len(), 1, "Должно быть одно событие (дедупликация)");
        assert!(
            matches!(&batch[0], FileEvent::Modified(p) if p == &path),
            "Событие должно быть Modified"
        );
    }

    #[test]
    fn test_collect_batch_empty_on_closed_channel() {
        let (tx, rx) = mpsc::channel::<FileEvent>();
        drop(tx); // Закрываем канал немедленно

        let batch = collect_batch(&rx, 100, 200);
        assert!(batch.is_empty(), "Пустой батч при закрытом канале");
    }

    /// Одиночная правка закрывается коротким окном `quick_ms`, а не полной
    /// тишиной `debounce_ms`: одно событие — пачка возвращается быстро.
    #[test]
    fn test_poll_batch_quick_window_single_event() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            tx.send(FileEvent::Modified(PathBuf::from("/tmp/a.py")))
                .unwrap();
            // Держим канал живым, чтобы окно истекло тишиной, а не обрывом.
            std::thread::sleep(Duration::from_millis(200));
        });

        let started = Instant::now();
        let batch = poll_batch(&rx, 100, 50, 2000, 2000)
            .unwrap()
            .expect("должна вернуться пачка");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "одиночная правка не должна ждать debounce_ms"
        );
        assert!(batch.settled, "пачка закрыта тишиной окна");
        assert_eq!(batch.events.len(), 1, "один файл");
    }

    /// Два события по одному пути (данные + метаданные) — по-прежнему один
    /// файл, и на пакетный режим они не переключают.
    #[test]
    fn test_poll_batch_quick_window_same_path_twice() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let p = PathBuf::from("/tmp/a.py");
            tx.send(FileEvent::Created(p.clone())).unwrap();
            std::thread::sleep(Duration::from_millis(10));
            tx.send(FileEvent::Modified(p)).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        });

        let started = Instant::now();
        let batch = poll_batch(&rx, 100, 50, 2000, 2000)
            .unwrap()
            .expect("должна вернуться пачка");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "повтор по тому же пути не включает пакетный режим"
        );
        assert!(batch.settled);
        assert_eq!(batch.events.len(), 1, "дедупликация по пути");
    }

    /// Файл, который пишется без перерыва, не держит окно одиночной правки
    /// бесконечно: срабатывает потолок `batch_ms`, пачка помечена неполной.
    #[test]
    fn test_poll_batch_quick_window_respects_batch_ceiling() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let p = PathBuf::from("/tmp/log.txt");
            for _ in 0..100 {
                if tx.send(FileEvent::Modified(p.clone())).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let started = Instant::now();
        let batch = poll_batch(&rx, 100, 50, 2000, 300)
            .unwrap()
            .expect("должна вернуться пачка");
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(300) && took < Duration::from_millis(900),
            "потолок batch_ms должен закрыть пачку, прошло {:?}",
            took
        );
        assert!(!batch.settled, "поток не утих — пачка неполная");
        assert_eq!(batch.events.len(), 1);
    }

    /// Событие по второму файлу переключает в пакетный режим: пачка ждёт
    /// тишины `debounce_ms`.
    #[test]
    fn test_poll_batch_new_path_switches_to_batch_mode() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            tx.send(FileEvent::Modified(PathBuf::from("/tmp/a.py")))
                .unwrap();
            std::thread::sleep(Duration::from_millis(10));
            tx.send(FileEvent::Modified(PathBuf::from("/tmp/b.py")))
                .unwrap();
            std::thread::sleep(Duration::from_millis(500));
        });

        let started = Instant::now();
        let batch = poll_batch(&rx, 100, 50, 300, 2000)
            .unwrap()
            .expect("должна вернуться пачка");
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "новый путь обязан доехать до тишины debounce_ms"
        );
        assert!(batch.settled);
        assert_eq!(batch.events.len(), 2, "оба файла в пачке");
    }

    /// `quick_ms = 0` — одиночный режим выключен, пауза прежняя.
    #[test]
    fn test_poll_batch_quick_zero_uses_debounce() {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            tx.send(FileEvent::Modified(PathBuf::from("/tmp/a.py")))
                .unwrap();
            std::thread::sleep(Duration::from_millis(500));
        });

        let started = Instant::now();
        let batch = poll_batch(&rx, 100, 0, 300, 2000)
            .unwrap()
            .expect("должна вернуться пачка");
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "при quick_ms = 0 пауза прежняя — debounce_ms"
        );
        assert!(batch.settled);
        assert_eq!(batch.events.len(), 1);
    }
}

#[cfg(test)]
mod boundary_tests {
    use super::*;
    use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
    use notify::EventKind;
    use std::io::{Error, ErrorKind};
    use tempfile::TempDir;

    #[test]
    fn normal_events_do_not_replace_a_pending_rescan() {
        let root = PathBuf::from("repo");
        let mut batch = HashMap::new();
        record_event(&mut batch, FileEvent::Created(root.clone()));
        record_event(&mut batch, FileEvent::Rescan(root.clone(), "rescan".into()));
        record_event(&mut batch, FileEvent::Modified(root.clone()));
        assert!(matches!(batch.get(&root), Some(FileEvent::Rescan(..))));
    }

    /// Классификатор видит то же, что полный обход: ссылка не файл и не
    /// каталог, отсутствие — удаление, прочие ошибки — живой файл (#113).
    #[test]
    fn entry_kind_matches_the_full_walk() {
        let cases = [
            (Ok((true, false, false)), EntryKind::Link),
            (Ok((true, true, false)), EntryKind::Link),
            (Ok((false, true, false)), EntryKind::Dir),
            (Ok((false, false, true)), EntryKind::File),
            (Ok((false, false, false)), EntryKind::Link),
            (
                Err(Error::new(ErrorKind::NotFound, "нет")),
                EntryKind::Missing,
            ),
            (
                Err(Error::new(ErrorKind::PermissionDenied, "занят")),
                EntryKind::Unknown,
            ),
        ];
        for (meta, expected) in cases {
            assert_eq!(entry_kind_from(meta), expected);
        }
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("a.bsl");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(entry_kind(&file), EntryKind::File);
        assert_eq!(entry_kind(tmp.path()), EntryKind::Dir);
        assert_eq!(entry_kind(&tmp.path().join("нет")), EntryKind::Missing);
    }

    /// Ссылка и точка повторной обработки не раскрываются и не читаются:
    /// прежняя запись по такому пути уходит, как при полном обходе.
    #[test]
    fn links_are_not_expanded_by_incremental_events() {
        let path = Path::new("repo/link");
        for kind in [
            EventKind::Create(CreateKind::Folder),
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
            EventKind::Modify(ModifyKind::Any),
        ] {
            assert!(matches!(
                classify_kind(&kind, EntryKind::Link, path, || true),
                Some(FileEvent::Deleted(_))
            ));
        }
        assert!(matches!(
            classify_kind(
                &EventKind::Modify(ModifyKind::Any),
                EntryKind::Unknown,
                path,
                || true
            ),
            Some(FileEvent::Modified(_))
        ));
    }

    /// Старое имя при смене только регистра на нечувствительной ФС ещё
    /// открывается, но на диске записи с таким написанием нет (#116).
    #[test]
    fn case_only_rename_drops_the_old_key() {
        let from = EventKind::Modify(ModifyKind::Name(RenameMode::From));
        let path = Path::new("repo/Module.bsl");
        for entry in [EntryKind::File, EntryKind::Dir] {
            assert!(matches!(
                classify_kind(&from, entry, path, || false),
                Some(FileEvent::Deleted(_))
            ));
        }
        assert!(matches!(
            classify_kind(&from, EntryKind::File, path, || true),
            Some(FileEvent::Modified(_))
        ));
        let to = EventKind::Modify(ModifyKind::Name(RenameMode::To));
        assert!(matches!(
            classify_kind(&to, EntryKind::Dir, path, || true),
            Some(FileEvent::Created(_))
        ));

        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("Module.bsl");
        std::fs::write(&real, "x").unwrap();
        assert!(name_present_exactly(&real));
        let other_case = tmp.path().join("MODULE.bsl");
        assert!(!name_present_exactly(&other_case));
        assert!(matches!(
            classify_event(&from, &other_case, true),
            Some(FileEvent::Deleted(_))
        ));
        assert!(matches!(
            classify_event(&EventKind::Modify(ModifyKind::Any), &real, false),
            Some(FileEvent::Modified(_))
        ));
        // Без признака «старое имя» точное написание не сверяется: обычное
        // событие по пути другим регистром остаётся правкой, как раньше.
        if real.exists() && other_case.exists() {
            assert!(matches!(
                classify_event(&EventKind::Modify(ModifyKind::Any), &other_case, false),
                Some(FileEvent::Modified(_))
            ));
        }
        assert!(matches!(
            classify_event(&EventKind::Remove(RemoveKind::Any), &real, false),
            Some(FileEvent::Deleted(_))
        ));
    }

    /// Исчезнувший каталог с точкой в имени не отсеивается по расширению:
    /// иначе его файлы остаются в индексе (#116). Живой двоичный файл
    /// по-прежнему отсеивается.
    #[test]
    fn vanished_dotted_directory_reaches_the_worker() {
        let tmp = TempDir::new().unwrap();
        assert!(event_can_change_index(
            &tmp.path().join("Обработка.v2"),
            None,
            &[]
        ));
        let dir = tmp.path().join("Отчёт.old");
        std::fs::create_dir(&dir).unwrap();
        assert!(event_can_change_index(&dir, None, &[]));
        let binary = tmp.path().join("queue.db");
        std::fs::write(&binary, "x").unwrap();
        assert!(!event_can_change_index(&binary, None, &[]));
        // Опись выгрузки нужна надстройке 1С, прочим репозиториям — нет.
        let dump_info = dir.join("ConfigDumpInfo.xml");
        std::fs::write(&dump_info, "<x/>").unwrap();
        assert!(event_can_change_index(&dump_info, Some("bsl"), &[]));
        assert!(!event_can_change_index(&dump_info, None, &[]));
    }
}
