"""Что написано в эталонном коде. Считается из текста эталона, а не из ответов сервера: иначе общая ошибка
сервера попала бы и в ожидаемое."""

from __future__ import annotations

import ast
import re
import subprocess
from collections import deque
from pathlib import Path
from typing import Any, NamedTuple

from . import fixtures as f


class Proc(NamedTuple):
    name: str
    start: int
    end: int
    path: str


class Call(NamedTuple):
    caller: str
    callee: str         # как написано в коде: «РаботаСЗаказами.РассчитатьСумму»
    line: int
    path: str
    target: Proc | None  # None - метод платформы
    stack: tuple[str, ...]  # охватывающие блоки: loop, try, if

    @property
    def name(self) -> str:
        return self.callee.split(".")[-1] if self.target else self.callee


HEAD = re.compile(r"^\s*(?:Асинх\s+)?(?:Процедура|Функция|Function|Procedure)\s+(\w+)\s*\(", re.I)
TAIL = re.compile(r"\b(?:КонецПроцедуры|КонецФункции|EndFunction|EndProcedure)\b", re.I)
BLOCKS = [("loop", r"(?:Для|Пока)\b", "КонецЦикла"), ("try", "Попытка", "КонецПопытки"), ("if", r"Если\b", "КонецЕсли")]
NOT_CALLS = {"если", "иначеесли", "пока", "возврат", "и", "или", "не", "из"}


def code(text: str) -> list[str]:
    """Строки модуля без комментариев, директив и содержимого строковых литералов."""
    text = re.sub(r'"(?:[^"]|"")*"|//[^\n]*', lambda m: '""' + "\n" * m[0].count("\n") if m[0][0] == '"' else "", text.lstrip("\ufeff"))
    return ["" if x.lstrip().startswith("#") else x for x in text.split("\n")]


class Code:
    """Процедуры, вызовы и блоки модулей 1С."""

    def __init__(self, files: dict[str, str]):
        self.procs: list[Proc] = []
        self.calls: list[Call] = []
        self.blocks: dict[str, list[tuple[str, int, int, int]]] = {}  # процедура: вид, начало, конец, вложенность
        texts = {p: code(t) for p, t in files.items() if p.endswith(".bsl")}
        for path, lines in texts.items():
            start, name = 0, ""
            for n, line in enumerate(lines, 1):
                if m := HEAD.match(line):
                    start, name = n, m[1]
                if TAIL.search(line) and name:
                    self.procs.append(Proc(name, start, n, path))
                    name = ""
        for p in self.procs:
            self._body(p, texts[p.path])

    def _body(self, p: Proc, lines: list[str]) -> None:
        stack: list[tuple[str, int]] = []
        out = self.blocks.setdefault(p.name, [])
        for n in range(p.start, p.end + 1):
            line = HEAD.sub("", lines[n - 1]) if n == p.start else lines[n - 1]
            for kind, begin, end in BLOCKS:
                if re.match(rf"\s*{end}\b", line):
                    _, at = stack.pop()
                    out.append((kind, at, n, len(stack)))
                elif re.match(rf"\s*{begin}", line):
                    stack.append((kind, n))
            for m in re.finditer(r"(?<![\w.])(Новый\s+)?([^\W\d][\w.]*)\s*\(", line):
                if not m[1] and m[2].lower() not in NOT_CALLS:
                    self.calls.append(Call(p.name, m[2], n, p.path, self._target(m[2], p.path), tuple(k for k, _ in stack)))

    def _target(self, callee: str, path: str) -> Proc | None:
        module, _, name = callee.rpartition(".")
        where = f"CommonModules/{module}/Ext/Module.bsl" if module else path
        return next((p for p in self.procs if p.path == where and p.name == name), None)

    def proc(self, name: str) -> Proc:
        return next(p for p in self.procs if p.name == name)

    def chain(self, start: str, end: str) -> tuple[Call, ...]:
        """Самая короткая цепочка вызовов."""
        todo: deque[tuple[Call, ...]] = deque([(c,) for c in self.calls if c.caller == start])
        while todo:
            way = todo.popleft()
            if way[-1].name == end:
                return way
            todo.extend((*way, c) for c in self.calls if c.caller == way[-1].name and len(way) < 8)
        raise LookupError(f"{start} → {end}")

    def below(self, root: str, depth: int) -> list[tuple[int, Call]]:
        """Дерево вызовов: (глубина, вызов)."""
        out, level = [], [root]
        for d in range(1, depth + 1):
            found = [c for n in level for c in self.calls if c.caller == n]
            out += [(d, c) for c in found]
            level = [c.name for c in found]
        return out


# ─────────────────────────── метаданные 1С ───────────────────────────

TYPES = {"string": "Строка", "decimal": "Число", "CatalogRef": "СправочникСсылка", "EnumRef": "ПеречислениеСсылка"}
KINDS = {"attrs": "attr", "dims": "register_dim"}
EVENTS = {"BeforeWrite": "ПередЗаписью", "OnWrite": "ПриЗаписи", "OnOpen": "ПриОткрытии", "OnChange": "ПриИзменении"}


def type_name(t: str) -> str:
    kind, _, name = t.partition(".")
    return TYPES[kind] + (f".{name}" if name else "")


def links() -> set[tuple[str, str, str, str]]:
    """(вид, откуда, реквизит, куда)."""
    out = set()
    for o in f.OBJECTS:
        name = f"{o['t']}.{o['n']}"
        fields = [(kind, n, t) for key, kind in KINDS.items() for n, t in o.get(key, [])]
        fields += [("tabular_attr", f"{tab}.{n}", t) for tab, rows in o.get("tabs", []) for n, t in rows]
        out |= {(kind, name, n, t.replace("Ref.", ".")) for kind, n, t in fields if "." in t}
        out |= {("owner", name, "", x) for x in o.get("owners", [])} | {("recorder", name, "", x) for x in o.get("records", [])}
        if o.get("dcs"):  # запрос набора данных читает документ
            out.add(("dcs_query", name, f"{o['dcs']}.НаборПродажи", "Document.ЗаказКлиента"))
    return out


def link_path(start: str, end: str) -> tuple[tuple[str, str, str, str], ...]:
    todo: deque[tuple] = deque([(x,) for x in sorted(links()) if x[1] == start])
    while todo:
        way = todo.popleft()
        if way[-1][3] == end:
            return way
        todo.extend((*way, x) for x in sorted(links()) if x[1] == way[-1][3] and len(way) < 6)
    raise LookupError(f"{start} → {end}")


def links_around(obj: str, incoming: bool, depth: int = 1) -> list[tuple[int, tuple[str, str, str, str]]]:
    near, far = (3, 1) if incoming else (1, 3)
    out, seen, level = [], {obj}, [obj]
    for d in range(1, depth + 1):
        found = [x for x in sorted(links()) if x[near] in level]
        out += [(d, x) for x in found]
        level = [x[far] for x in found if x[far] not in seen]
        seen |= set(level)
    return out


# ─────────────────────────── Python и git ───────────────────────────

def python(text: str) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Функции и классы файла."""
    lines, funcs, classes = text.split("\n"), [], []

    def one(node: Any) -> dict[str, Any]:
        doc = node.body[0] if ast.get_docstring(node) else None
        return {"name": node.name, "line_start": node.lineno, "line_end": node.end_lineno,
                "body": "\n".join(lines[node.lineno - 1:node.end_lineno]), "docstring": ast.get_source_segment(text, doc) if doc else None}
    for node in ast.parse(text).body:
        if isinstance(node, ast.ClassDef):
            classes.append({**one(node), "bases": f"({', '.join(ast.unparse(b) for b in node.bases)})" if node.bases else None})
        for fn in node.body if isinstance(node, ast.ClassDef) else [node]:
            if isinstance(fn, ast.FunctionDef):
                funcs.append({**one(fn), "args": f"({ast.unparse(fn.args)})", "is_async": False, "return_type": ast.unparse(fn.returns) if fn.returns else None,
                              "qualified_name": f"{node.name}.{fn.name}" if fn is not node else None})
    return funcs, classes


def git(root: Path, *args: str) -> str:
    return subprocess.run(["git", "-C", str(root), "-c", "core.quotepath=false", *args], env=f.git_env(), check=True,
                          capture_output=True, text=True, encoding="utf-8").stdout


# ─────────────────────────── сравнение ───────────────────────────

NO = object()  # такого поля в записи быть не должно


def gaps(got: Any, want: Any, at: str = "") -> list[str]:
    """Чем ответ отличается от эталона. Список сравнивается в любом порядке, кортеж - в заданном. Новое поле
    ошибкой не считается: ответ могли дополнить, и это видно в сравнении версий. Лишняя строка - ошибка."""
    if want is NO:
        return [] if got is None else [f"{at}: лишнее {got!r}"]
    if isinstance(want, dict):
        if not isinstance(got, dict):
            return [f"{at}: {got!r} вместо записи"]
        return [x for k, v in want.items() for x in gaps(got.get(k), v, f"{at}.{k}".strip("."))]
    if isinstance(want, tuple):
        if not isinstance(got, list) or len(got) != len(want):
            return [f"{at}: {got!r} вместо {list(want)!r}"]
        return [x for i, (a, b) in enumerate(zip(got, want)) for x in gaps(a, b, f"{at}[{i}]")]
    if isinstance(want, list):
        if not isinstance(got, list):
            return [f"{at}: {got!r} вместо списка"]
        rest, out = list(got), []
        for w in want:
            i = next((i for i, g in enumerate(rest) if not gaps(g, w)), None)
            if i is None:
                out.append(f"{at}: нет { {k: v for k, v in w.items() if v is not NO} if isinstance(w, dict) else w!r}")
            else:
                rest.pop(i)
        return out + [f"{at}: лишнее {g!r}" for g in rest]
    return [] if type(got) is type(want) and got == want else [f"{at}: {got!r} вместо {want!r}"]
