//! Остановка сигналом (#214): копирование прерывается между файлами и шагами и
//! проходит обычный откат. Повторный сигнал завершает программу сразу.

use anyhow::{bail, Result};
use std::sync::atomic::{AtomicBool, Ordering};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// Код завершения по второму сигналу, как у остановленных с клавиатуры программ.
const EXIT_INTERRUPTED: i32 = 130;

/// Начать слушать `SIGINT` и `SIGTERM` (в Windows — Ctrl+C). Возвращается, когда
/// обработчики уже установлены: сигнал, пришедший сразу после этого, не
/// завершит программу без отката.
pub fn listen() {
    let (ready, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let Ok(runtime) = runtime else {
            return;
        };
        runtime.block_on(async move {
            let Ok(mut signals) = Signals::new() else {
                return;
            };
            let _ = ready.send(());
            while signals.recv().await {
                if INTERRUPTED.swap(true, Ordering::SeqCst) {
                    std::process::exit(EXIT_INTERRUPTED);
                }
                eprintln!("Остановка по сигналу, созданное удаляется");
            }
        });
    });
    // Обработчик не установился — канал закроется, копирование пойдёт без него.
    let _ = wait.recv();
}

/// Ошибка, если пришёл сигнал остановки.
pub fn check() -> Result<()> {
    if INTERRUPTED.load(Ordering::SeqCst) {
        bail!("остановлено сигналом");
    }
    Ok(())
}

#[cfg(unix)]
struct Signals {
    int: tokio::signal::unix::Signal,
    term: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            int: signal(SignalKind::interrupt())?,
            term: signal(SignalKind::terminate())?,
        })
    }

    async fn recv(&mut self) -> bool {
        tokio::select! {
            got = self.int.recv() => got.is_some(),
            got = self.term.recv() => got.is_some(),
        }
    }
}

#[cfg(windows)]
struct Signals(tokio::signal::windows::CtrlC);

#[cfg(windows)]
impl Signals {
    fn new() -> std::io::Result<Self> {
        tokio::signal::windows::ctrl_c().map(Self)
    }

    async fn recv(&mut self) -> bool {
        self.0.recv().await.is_some()
    }
}
