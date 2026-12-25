"""Запуск демона и MCP-сервера в изолированном каталоге и клиент MCP по HTTP.

Рабочий CODE_INDEX_HOME пользователя не трогается: демон получает собственный
каталог и собственный порт.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import signal
import socket
import stat
import subprocess
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

PROTOCOL = "2025-06-18"
# Без прокси: запросы идут только на localhost. Один на всех: в Windows новый каждый раз читает хранилище сертификатов.
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


class Down(RuntimeError):
    """Программа упала или зависла. Повтором прогона это не снимается."""


class McpClient:
    until = float("inf")  # когда кончается время прогона: дальше сервер считается зависшим

    def __init__(self, url: str, timeout: float = 60.0):
        self.url = url
        self.timeout = timeout
        self.session: str | None = None
        self._id = 0

    def _post(self, payload: dict[str, Any], timeout: float | None = None) -> dict[str, Any]:
        headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
        if self.session:
            headers["Mcp-Session-Id"] = self.session
            headers["Mcp-Protocol-Version"] = PROTOCOL
        req = urllib.request.Request(self.url, data=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
                                     headers=headers, method="POST")
        limit = min(timeout or self.timeout, max(McpClient.until - time.monotonic(), 1))
        end, data = time.monotonic() + limit, b""
        with OPENER.open(req, timeout=limit) as resp:
            sid = resp.headers.get("Mcp-Session-Id")
            while chunk := resp.read1(65536):  # пока инструмент работает, сервер шлёт пустые строки, и таймаут сокета не наступает
                data += chunk
                if time.monotonic() > end:
                    raise TimeoutError("timed out")
        raw = data.decode("utf-8", errors="replace")
        if sid:
            self.session = sid
        for chunk in ([raw] if raw.lstrip().startswith("{") else
                      [ln[5:].strip() for ln in raw.splitlines() if ln.startswith("data:")]):
            if not chunk:
                continue
            try:
                obj = json.loads(chunk)
            except json.JSONDecodeError:
                continue
            if isinstance(obj, dict) and ("result" in obj or "error" in obj):
                return obj
        return {}

    def connect(self) -> None:
        self._id += 1
        reply = self._post({"jsonrpc": "2.0", "id": self._id, "method": "initialize", "params": {
            "protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "code-index-map", "version": "1"}}})
        if "error" in reply:
            raise RuntimeError(f"initialize: {reply['error']}")
        self._post({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})

    def list_tools(self) -> list[dict[str, Any]]:
        self._id += 1
        reply = self._post({"jsonrpc": "2.0", "id": self._id, "method": "tools/list", "params": {}})
        if "error" in reply:
            raise RuntimeError(f"tools/list: {reply['error']}")
        return list(reply["result"]["tools"])

    def call(self, name: str, args: dict[str, Any], timeout: float | None = None) -> dict[str, Any]:
        """Вернуть {ok, kind, data, text}.

        kind: json | text | tool_error | rpc_error | transport
        """
        self._id += 1

        def pack(ok: bool, kind: str, data: Any, text: str) -> dict[str, Any]:
            return {"ok": ok, "kind": kind, "data": data, "text": text}

        try:
            reply = self._post({"jsonrpc": "2.0", "id": self._id, "method": "tools/call",
                                "params": {"name": name, "arguments": args}}, timeout)
        except urllib.error.HTTPError as exc:
            return pack(False, "transport", None, f"HTTP {exc.code}: {exc.read().decode('utf-8', 'replace')[:2000]}")
        except (OSError, urllib.error.URLError) as exc:
            return pack(False, "transport", None, f"{type(exc).__name__}: {exc}")
        if not reply:
            return pack(False, "transport", None, "пустой ответ HTTP")
        if "error" in reply:
            return pack(False, "rpc_error", reply["error"], json.dumps(reply["error"], ensure_ascii=False))
        result = reply.get("result", {})
        content = result.get("content") or []
        text = "".join(c.get("text", "") for c in content if isinstance(c, dict))
        try:
            data, kind = json.loads(text), "json"
        except json.JSONDecodeError:
            data, kind = text, "text"
        if result.get("isError"):
            return pack(False, "tool_error", data, text)
        return pack(True, kind, data, text)


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def tail(path: Path, lines: int = 25) -> str:
    try:
        return "\n".join(path.read_text(encoding="utf-8", errors="replace").splitlines()[-lines:])
    except OSError:
        return "<журнал недоступен>"


class Stand:
    """Демон + serve + клиент. Используется как контекстный менеджер."""

    def __init__(self, binary: Path, workspace: Path, repos: list[dict[str, Any]]):
        self.binary = binary.resolve()
        self.ws = workspace
        self.repos = repos
        self.home = workspace / "home"
        self.procs: list[tuple[subprocess.Popen, Any]] = []
        self.client: McpClient | None = None
        self.port = 0
        self.env = dict(os.environ)
        for key in list(self.env):
            if key.startswith(("CODE_INDEX_", "GIT_")):
                del self.env[key]
        self.env["GIT_CONFIG_GLOBAL"] = self.env["GIT_CONFIG_SYSTEM"] = os.devnull  # diff.noprefix и подобное меняет ответы git_*
        self.env["CODE_INDEX_HOME"] = str(self.home)
        self.env["RUST_LOG"] = "info"
        self.env["TZ"] = "UTC"  # даты без пояса сервер читает по местному времени
        if os.name == "nt":
            self.env["CODE_INDEX_DAEMON_DETACHED"] = "1"  # иначе daemon run запускает отвязанную копию и выходит

    def write_config(self) -> None:
        self.home.mkdir(parents=True, exist_ok=True)
        out = ['[daemon]', 'http_host = "127.0.0.1"', "http_port = 0", 'log_level = "info"', ""]
        for r in self.repos:
            out += ["[[paths]]", f"path = {json.dumps(str(Path(r['path']).resolve()), ensure_ascii=False)}",
                    f'alias = "{r["alias"]}"', f'language = "{r["language"]}"', "debounce_ms = 200", "batch_ms = 200"]
            if r.get("git"):
                out.append("git = true")
            out.append("")
        (self.home / "daemon.toml").write_text("\n".join(out), encoding="utf-8")

    def _spawn(self, args: list[str], log: str) -> subprocess.Popen:
        handle = (self.ws / log).open("ab")
        flags = getattr(subprocess, "CREATE_NO_WINDOW", 0) if os.name == "nt" else 0
        proc = subprocess.Popen([str(self.binary), *args], env=self.env, stdin=subprocess.DEVNULL, stdout=handle,
                                stderr=subprocess.STDOUT, creationflags=flags)
        self.procs.append((proc, handle))
        return proc

    def start(self, ready_timeout: float = 120.0) -> "Stand":
        self.write_config()
        daemon = self._spawn(["daemon", "run"], "daemon.log")
        self._wait(lambda: (self.home / "daemon.json").is_file(), daemon, ready_timeout, "daemon.log")
        attempts = 5
        while True:
            try:
                self._serve(ready_timeout)
                self.wait_ready(ready_timeout)
                return self
            except Exception:
                attempts -= 1
                if not attempts or not self._port_taken():
                    raise
                self.procs.pop()[1].close()
                (self.ws / "serve.log").unlink()  # следующую попытку судим только по её журналу

    def _serve(self, ready_timeout: float) -> None:
        self.port = free_port()
        serve = self._spawn(["serve", "--transport", "http", "--host", "127.0.0.1", "--port", str(self.port),
                             "--config", str(self.home / "daemon.toml")], "serve.log")

        def port_open() -> bool:
            try:
                with socket.create_connection(("127.0.0.1", self.port), timeout=0.5):
                    return True
            except OSError:
                return False
        self._wait(port_open, serve, ready_timeout, "serve.log")
        self.client = McpClient(f"http://127.0.0.1:{self.port}/mcp")
        self.client.connect()

    def _port_taken(self) -> bool:
        """Порт заняли между free_port() и запуском serve: сервер исправен, нужен другой порт."""
        try:
            self.procs[-1][0].wait(timeout=5)
        except subprocess.TimeoutExpired:
            return False
        return bool(re.search(r"os error (98|48|10048|10013)\b", tail(self.ws / "serve.log")))

    def _wait(self, cond, proc: subprocess.Popen, timeout: float, log: str) -> None:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if cond():
                return
            if proc.poll() is not None:
                raise RuntimeError(f"процесс завершился с кодом {proc.returncode}\n{tail(self.ws / log)}")
            time.sleep(0.1)
        raise RuntimeError(f"не дождались запуска\n{tail(self.ws / log)}")

    def states(self) -> dict[str, str]:
        res = self.client.call("health", {})
        data = res["data"]
        if isinstance(data, dict) and isinstance(data.get("result"), dict):
            data = data["result"]
        out = {}
        for item in (data or {}).get("repos", []) if isinstance(data, dict) else []:
            out[item.get("repo")] = (item.get("path_status") or {}).get("status")
        return out

    def wait_ready(self, timeout: float = 120.0) -> None:
        want = {r["alias"] for r in self.repos}
        deadline = time.monotonic() + timeout
        last: Any = None
        while time.monotonic() < deadline:
            if self.alive():
                raise RuntimeError(f"упал процесс {self.alive()}\n{tail(self.ws / (self.alive()[0] + '.log'))}")
            last = self.states()
            if want and all(last.get(a) == "ready" for a in want):
                return
            time.sleep(0.2)
        raise RuntimeError(f"репозитории не готовы за {timeout:.0f} с: {last}\n{tail(self.ws / 'daemon.log')}")

    def alive(self) -> list[str]:
        """Имена процессов, которые упали во время проверки."""
        names = ["daemon", "serve"]
        return [names[i] for i, (p, _) in enumerate(self.procs[:2]) if p.poll() is not None]

    def kill(self) -> None:
        """Остановить зависший сервер: дальше alive() покажет его как упавший. Если он отвечает
        на новое соединение, завис не он: вызовы идут по 8 сразу, и одна пауза машины задержит все."""
        proc, log = self.procs[1]
        over = time.monotonic() > McpClient.until
        if not over:
            try:
                return McpClient(self.client.url, 10).connect()
            except Exception:  # noqa: BLE001 - не ответил и сейчас
                pass
        log.write(("время прогона вышло, сервер отвечает слишком долго" if over else "сервер дважды подряд не ответил").encode() + ", сканер его остановил\n".encode())
        log.flush()
        proc.kill()
        proc.wait()

    def stop(self) -> None:
        for proc, handle in reversed(self.procs):
            if proc.poll() is None:
                if os.name == "nt":
                    proc.terminate()
                else:
                    proc.send_signal(signal.SIGTERM)
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=10)
            handle.close()
        self.procs.clear()

    def __enter__(self) -> "Stand":
        try:
            return self.start()
        except BaseException:
            self.stop()
            raise

    def __exit__(self, *exc) -> None:
        self.stop()


def remove(path: Path) -> None:
    """Удалить папку вместе с файлами только для чтения: такими git в Windows делает свои объекты."""
    if os.name == "nt":
        for root, _dirs, files in os.walk(path):
            for name in files:
                try:
                    os.chmod(os.path.join(root, name), stat.S_IWRITE)
                except OSError:
                    pass
    shutil.rmtree(path, ignore_errors=True)


def run_cli(binary: Path, args: list[str], home: Path, timeout: float = 120.0) -> subprocess.CompletedProcess:
    env = {k: v for k, v in os.environ.items() if not k.startswith("CODE_INDEX_")}
    env["CODE_INDEX_HOME"] = str(home)
    home.mkdir(parents=True, exist_ok=True)
    left = McpClient.until - time.monotonic()
    if left <= 0:
        raise Down(f"время прогона вышло до команды {args[0]}")
    try:
        r = subprocess.run([str(binary), *args], env=env, stdin=subprocess.DEVNULL, capture_output=True,
                           text=True, encoding="utf-8", errors="replace", timeout=min(timeout, left))
    except subprocess.TimeoutExpired as exc:
        raise Down(f"команда {args[0]} зависла: нет ответа {exc.timeout:.0f} с") from exc
    if r.returncode < 0 or r.returncode == 101 or r.returncode >= 0xC0000000:  # сигнал, паника Rust, исключение Windows
        raise Down(f"команда {args[0]} упала, код {r.returncode}: {(r.stderr or r.stdout)[-400:]}")
    return r
