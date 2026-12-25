"""Обёртка над MCP-клиентом: ответы, учёт вызовов и запись результатов проверок."""

from __future__ import annotations

import fnmatch
import json
import re
import threading
import time
from typing import Any, Callable

from .server import McpClient

AREAS = {"tool": "Инструмент", "param": "Параметр", "answer": "Формирование ответа", "index": "Индекс", "source": "Исходный код"}
VOLATILE = {"indexed_at", "mtime", "resolved_at", "updated_at", "uncompressed_bytes", "compressed_bytes", "exclude_dirs",
            "exclude_dirs_note", "aliases_note", "score", "version"}


def fields(o: Any, at: str = "") -> set[str]:
    """Пути полей ответа: result[].line. Ключ, который сам данные (путь файла в grep_code), записан как «*»."""
    if isinstance(o, list):
        return {p for v in o for p in fields(v, at + "[]")}
    out: set[str] = set()
    if isinstance(o, dict):
        for k, v in o.items():
            p = (at + "." if at else "") + (k if re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", k) else "*")
            out |= {p} | fields(v, p)
    return out


class Answer:
    """Ответ инструмента с единым доступом к данным и ошибке."""

    def __init__(self, tool: str, args: dict[str, Any], raw: dict[str, Any]):
        self.tool, self.args, self.raw = tool, args, raw
        self.data, self.text, self.kind = raw["data"], raw["text"], raw["kind"]

    @property
    def body(self) -> Any:
        d = self.data
        return d["result"] if isinstance(d, dict) and "result" in d else d

    @property
    def pending(self) -> bool:
        return isinstance(self.data, dict) and self.data.get("status") in ("indexing", "initial_indexing", "pending")

    @property
    def error(self) -> str | None:
        if self.kind in ("rpc_error", "transport", "tool_error"):
            return self.text or self.kind
        for d in (self.data, self.body):
            if isinstance(d, dict) and d.get("error"):
                return str(d["error"])
        if isinstance(self.data, dict) and "result" not in self.data and self.data.get("status") and self.data.get("message"):
            return f"status={self.data.get('status')}: {self.data.get('message', '')}"
        if self.kind == "text" and re.match(r'\s*\{\s*"error"', self.text):
            return self.text
        return None

    @property
    def rows(self) -> list[Any]:
        b = self.body
        if isinstance(b, list):
            return b
        if isinstance(b, dict):
            for k in ("items", "results", "rows", "calls", "commits", "functions", "objects", "subscriptions", "handlers",
                      "schemas", "edges", "blocks", "path", "forms", "files", "classes"):
                if isinstance(b.get(k), list):
                    return b[k]
        return []

    @property
    def lines(self) -> dict[str, list]:
        """Для grep_*: {файл: строки}."""
        b = self.body
        return b["files"] if isinstance(b, dict) and isinstance(b.get("files"), dict) else {}

    def names(self, key: str = "name") -> list[str]:
        return [r.get(key) for r in self.rows if isinstance(r, dict)]

    def warns_about(self, *words: str) -> bool:
        """Есть ли в ответе предупреждение, где упомянуто одно из слов."""
        def walk(o: Any, inside: bool) -> bool:
            if isinstance(o, dict):
                return any(walk(v, inside or bool(re.search(r"hint|warn|note|unknown|invalid|ignored|clamp|available|did_you|error|message", k)))
                           for k, v in o.items())
            if isinstance(o, list):
                return any(walk(v, inside) for v in o)
            return inside and isinstance(o, str) and any(w and w in o for w in words)
        return walk(self.data, False)

    def norm(self) -> str:
        """Ответ без времени, размеров и прочего, что меняется от запуска к запуску."""
        def clean(o: Any) -> Any:
            if isinstance(o, dict):
                return {k: clean(v) for k, v in sorted(o.items()) if k not in VOLATILE}
            if isinstance(o, list):
                return [clean(v) for v in o]
            return o
        if self.kind == "json":
            return json.dumps(clean(self.data), ensure_ascii=False, sort_keys=True)
        return self.text

    def short(self, limit: int = 700) -> str:
        t = self.text if self.text else self.kind
        return t if len(t) <= limit else t[:limit] + f" … (всего {len(t)} симв.)"


class Lab:
    """Один прогон: кэш вызовов, список проверок, известные issue."""

    def __init__(self, url: str, tools: list[dict[str, Any]], known: list[dict[str, Any]]):
        self.url = url
        self.schema = {t["name"]: t for t in tools}
        self.known = known
        self.checks: list[dict[str, Any]] = []
        self.calls: dict[str, Answer] = {}
        self.snap: dict[str, dict[str, Any]] = {}
        self.lock = threading.RLock()
        self.late = 0          # сколько вызовов подряд остались без ответа
        self.hung: Callable[[], None] = lambda: None  # остановить зависший сервер
        self.dead: Callable[[], list[str]] = lambda: []  # упавшие процессы стенда
        self.fallen: list[str] = []  # упавшие и зависшие временные серверы и команды

    def has(self, tool: str, param: str | None = None) -> bool:
        t = self.schema.get(tool)
        return bool(t) and (param is None or param in t["inputSchema"].get("properties", {}))

    def params(self, tool: str) -> dict[str, Any]:
        return self.schema[tool]["inputSchema"].get("properties", {})

    def required(self, tool: str) -> list[str]:
        return self.schema[tool]["inputSchema"].get("required", [])

    @staticmethod
    def key(tool: str, args: dict[str, Any]) -> str:
        return tool + " " + json.dumps(args, ensure_ascii=False, sort_keys=True)

    def call(self, tool: str, args: dict[str, Any], keep: bool = False) -> Answer:
        """Вызов в отдельной сессии MCP: сервер вырезает строки, уже отданные в этой же сессии."""
        key = self.key(tool, args)
        with self.lock:
            if key in self.calls:
                return self.calls[key]
        client = McpClient(self.url)
        try:
            if time.monotonic() > McpClient.until:  # отвечает, но так медленно, что прогон не закончить
                with self.lock:
                    if not self.dead():
                        self.hung()
            if self.dead():  # в Windows отказ в соединении занимает 2 с, а вызовов больше тысячи
                raise ConnectionRefusedError("сервер или демон уже не работает")
            client.connect()
            raw = client.call(tool, args)
        except Exception as exc:  # noqa: BLE001 — падение сервера тоже результат проверки
            raw = {"ok": False, "kind": "transport", "data": None, "text": f"{type(exc).__name__}: {exc}"}
        a = Answer(tool, args, raw)
        with self.lock:
            self.late = self.late + 1 if raw["kind"] == "transport" and "timed out" in raw["text"] else 0
            if self.late and self.late % 2 == 0:  # завис: дальше каждый вызов ждал бы столько же
                self.hung()
            self.calls[key] = a
            if keep:
                self.snap[key] = {"tool": tool, "args": args, "answer": re.sub(r"[^\"]*cimap-[a-z0-9_]+[\\/]+stand[\\/]*", "", a.norm())[:6000],
                                  "fields": None if a.error else sorted(fields(a.data))}
        return a

    def add(self, cid: str, title: str, ok: bool | None, *, tool: str | None = None, param: str | None = None, area: str = "answer",
            sev: str = "major", cause: str = "", call: Any = None, expected: str = "", actual: str = "", note: str = "",
            table: str | None = None, lang: str | None = None, at: str | None = None, crash: bool = False) -> bool | None:
        rec = {"id": cid, "title": title, "status": "skip" if ok is None else "pass" if ok else "fail", "tool": tool, "param": param,
               "area": area, "sev": sev, "cause": cause or cid}
        for k, v in (("table", table), ("lang", lang), ("at", at), ("note", note)):
            if v:
                rec[k] = v
        if crash:  # падение, а не случайность: удачный повтор его не снимает
            rec["crash"] = True
        if isinstance(call, Answer):
            rec["call"] = {"tool": call.tool, "args": call.args}
        elif call:
            rec["call"] = call
        if ok is not True:
            if cause == "server-down" and len(actual) > 1800:  # причина падения - в последних строках журнала
                actual = actual[:200] + "\n…\n" + actual[-1590:]
            rec["expected"], rec["actual"] = expected, actual[:1800]
            for k in self.known:
                if any(fnmatch.fnmatchcase(cid, p) for p in k["checks"]) and re.search(k.get("actual", ""), actual):
                    rec["known"] = {"url": k["url"], "title": k["title"]}
                    break
        elif expected:
            rec["expected"] = expected
        with self.lock:
            self.checks.append(rec)
        return ok
