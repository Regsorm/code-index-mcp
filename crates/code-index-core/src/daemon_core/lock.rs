// Глобальный PID-lock демона. Один на всю машину, путь из `paths::pid_file()`.
//
// В отличие от старого `src/pidlock.rs` (per-project), этот lock предотвращает
// запуск второго экземпляра демона параллельно с первым.
//
// Владение подтверждает блокировка ОС на соседнем файле `<pid-файл>.lck`, а не
// живость PID из файла: Windows повторно выдаёт номера процессов, и чужой живой
// процесс с тем же номером давал ложный отказ, а проверка «PID жив» и запись
// без блокировки пропускали два одновременных запуска. Блокировка ОС снимается
// сама при завершении процесса, поэтому устаревший PID-файл ничего не держит.
// PID-файл остаётся только сведением для людей и команд `status`/`stop`.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::paths;

/// RAII-guard глобального PID-lock. При drop удаляет PID-файл и снимает
/// блокировку ОС (закрытием файла `.lck`).
#[derive(Debug)]
pub struct DaemonPidLock {
    path: PathBuf,
    _guard: File,
}

/// Место уже занято другим владельцем: блокировка ОС держится живым процессом.
#[derive(Debug)]
pub struct LockBusy {
    /// Кто занимает место (для текста ошибки).
    pub who: String,
    /// PID из PID-файла владельца, если его удалось прочитать.
    pub pid: Option<u32>,
    /// Путь PID-файла.
    pub pid_path: PathBuf,
}

impl std::fmt::Display for LockBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.pid {
            Some(pid) => write!(
                f,
                "{} уже запущен (PID {}). PID-файл: {}",
                self.who,
                pid,
                self.pid_path.display()
            ),
            None => write!(
                f,
                "{} уже запущен (PID не прочитан). PID-файл: {}",
                self.who,
                self.pid_path.display()
            ),
        }
    }
}

impl std::error::Error for LockBusy {}

/// Попытаться захватить PID-lock. Если место держит живой процесс — ошибка
/// [`LockBusy`] с PID из файла.
pub fn acquire() -> Result<DaemonPidLock> {
    let state_dir = paths::ensure_state_dir()?;
    acquire_at(state_dir.join("daemon.pid"), "Демон code-index")
}

/// Путь файла блокировки ОС рядом с PID-файлом.
fn os_lock_path(pid_path: &Path) -> PathBuf {
    let mut name = pid_path.as_os_str().to_os_string();
    name.push(".lck");
    PathBuf::from(name)
}

/// Захватить PID-lock по произвольному пути. Используется демоном
/// (`daemon.pid`), разовой командой `index` и воркером демона (оба — на
/// `<repo>/.code-index/index.lock`, чтобы у одной `index.db` был один писатель).
pub fn acquire_at(pid_path: PathBuf, who: &str) -> Result<DaemonPidLock> {
    let lock_path = os_lock_path(&pid_path);
    let guard = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| {
            anyhow::anyhow!(
                "Не удалось открыть файл блокировки {}: {}",
                lock_path.display(),
                e
            )
        })?;
    match guard.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let pid = std::fs::read_to_string(&pid_path)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok());
            return Err(LockBusy {
                who: who.to_string(),
                pid,
                pid_path,
            }
            .into());
        }
        Err(TryLockError::Error(e)) => {
            anyhow::bail!("Не удалось заблокировать {}: {}", lock_path.display(), e);
        }
    }

    // Блокировка наша — значит прежний PID-файл (если он есть) устарел.
    if pid_path.exists() {
        eprintln!("[lock] Найден устаревший PID-файл, перезаписываем");
    }
    std::fs::write(&pid_path, std::process::id().to_string())?;
    Ok(DaemonPidLock {
        path: pid_path,
        _guard: guard,
    })
}

/// Прочитать PID из PID-файла (без проверки живости).
/// Если `CODE_INDEX_HOME` не задана — возвращает `None` (нет папки — нет PID).
pub fn read_pid() -> Option<u32> {
    let pid_path = paths::pid_file().ok()?;
    std::fs::read_to_string(&pid_path)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

impl Drop for DaemonPidLock {
    fn drop(&mut self) {
        // PID-файл удаляется, пока блокировка ещё наша: поле `_guard`
        // закрывается уже после тела `drop`.
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_is_refused_while_first_holds() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("index.lock");
        let first = acquire_at(pid_path.clone(), "Индексация пути").unwrap();
        let err = acquire_at(pid_path.clone(), "Индексация пути").unwrap_err();
        let busy = err.downcast_ref::<LockBusy>().expect("ожидался LockBusy");
        assert_eq!(busy.pid, Some(std::process::id()));
        drop(first);
        assert!(!pid_path.exists(), "PID-файл удаляется при освобождении");
        let again = acquire_at(pid_path.clone(), "Индексация пути").unwrap();
        drop(again);
    }

    #[test]
    fn stale_pid_of_live_foreign_process_does_not_block() {
        // Устаревший PID-файл с номером живого процесса (наш собственный PID —
        // заведомо живой) без блокировки ОС не должен давать отказ.
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("daemon.pid");
        std::fs::write(&pid_path, std::process::id().to_string()).unwrap();
        let lock = acquire_at(pid_path.clone(), "Демон code-index").unwrap();
        assert_eq!(
            std::fs::read_to_string(&pid_path).unwrap(),
            std::process::id().to_string()
        );
        drop(lock);
    }

    #[test]
    fn dead_pid_and_garbage_pid_file_are_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("daemon.pid");
        std::fs::write(&pid_path, "не число").unwrap();
        let lock = acquire_at(pid_path.clone(), "Демон code-index").unwrap();
        drop(lock);
        std::fs::write(&pid_path, u32::MAX.to_string()).unwrap();
        let lock = acquire_at(pid_path.clone(), "Демон code-index").unwrap();
        drop(lock);
    }

    #[test]
    fn concurrent_acquire_has_single_winner() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("daemon.pid");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = pid_path.clone();
                let b = barrier.clone();
                std::thread::spawn(move || {
                    b.wait();
                    let got = acquire_at(p, "Демон code-index");
                    // Держим выигравший захват, пока остальные пробуют.
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    got.is_ok()
                })
            })
            .collect();
        let winners = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|ok| *ok)
            .count();
        assert_eq!(winners, 1);
    }
}
