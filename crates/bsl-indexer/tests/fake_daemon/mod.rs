//! Поддельный демон для тестов `serve`: на любой запрос отвечает статусом пути `ready`.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

use serde_json::json;

/// Запустить демона; `serve` находит его по `$CODE_INDEX_HOME/daemon.json`.
pub fn start(home: &Path) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            std::thread::spawn(move || answer(socket));
        }
    });
    let info = json!({
        "pid": std::process::id(),
        "version": "test",
        "http_host": "127.0.0.1",
        "http_port": port,
        "started_at": "2026-12-24T00:00:00Z"
    });
    std::fs::write(home.join("daemon.json"), info.to_string()).unwrap();
}

/// Прочитать запрос целиком, ответить и дождаться, пока клиент закроет соединение.
/// Закрытие с непрочитанными данными Windows превращает в обрыв, и под нагрузкой
/// `serve` получал его вместо ответа.
fn answer(mut socket: TcpStream) {
    let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
    let (mut request, mut part) = (Vec::new(), [0u8; 4096]);
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        match socket.read(&mut part) {
            Ok(read) if read > 0 => request.extend_from_slice(&part[..read]),
            _ => return,
        }
    }
    let body = r#"{"status":"ready","path":"repo"}"#;
    let _ = write!(
        socket,
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.shutdown(Shutdown::Write);
    while matches!(socket.read(&mut part), Ok(read) if read > 0) {}
}
