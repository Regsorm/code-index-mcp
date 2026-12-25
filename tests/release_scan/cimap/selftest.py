"""Проверка самого сканера: испортить данные нарочно и убедиться, что проверка это видит."""

from __future__ import annotations

from pathlib import Path

from . import dbdump
from .effects import EFFECTS
from .index_checks import Db, integrity_facts
from .lab import Lab

DAMAGE = {
    "запись осталась от удалённого файла": ("DELETE FROM files WHERE id = (SELECT file_id FROM functions LIMIT 1)", "orphans.functions"),
    "функция пропала из поискового индекса": ("DELETE FROM fts_functions WHERE rowid = (SELECT id FROM functions LIMIT 1)", "ftscount.fts_functions"),
    "строка функции за концом файла": ("UPDATE functions SET line_end = 100000 WHERE id = (SELECT id FROM functions LIMIT 1)", "ranges.functions"),
    "в списке файл, которого нет на диске": ("UPDATE files SET path = 'nope.py' WHERE id = (SELECT id FROM files LIMIT 1)", "files"),
}


def run(lab: Lab, ws: Path) -> None:
    """Слепая проверка действия параметра прошла бы и на ответе без этого параметра."""
    by_id = {c["id"]: c for c in lab.checks}
    blind = []
    total = 0
    for e in EFFECTS:
        cid = f"{e.tool}.{e.param}.effect" + (f".{e.tag}" if e.tag else "")
        if by_id.get(cid, {}).get("status") != "pass":
            continue
        try:
            b = lab.calls.get(lab.key(e.tool, e.rest))
            if b is None:
                continue
            total += 1
            if e.tag != "right" and e.test(b, b):
                blind.append(cid)
        except Exception:  # noqa: BLE001 — исключение значит «проверка не прошла», это и требуется
            pass
    lab.add("scanner.effects", "Проверки параметров отличают ответ с параметром от ответа без него", not blind, area="source", sev="minor", cause="scanner-blind",
            expected=f"все {total} проверок не проходят на ответе без параметра", actual=f"слепых: {len(blind)}: {', '.join(blind[:20])}")
    for title, (sql, key) in DAMAGE.items():
        with Db(ws / "poly") as c:
            for name, in c.execute("SELECT name FROM sqlite_master WHERE type = 'trigger'").fetchall():
                c.execute(f'DROP TRIGGER "{name}"')
            try:
                c.execute(sql)
                failed = {k for k, _t, _n, ok, _w, _g in integrity_facts(c, ws / "poly") if not ok}
                got = f"сработали: {sorted(failed)}"
            except Exception as exc:  # noqa: BLE001
                failed, got = set(), f"{type(exc).__name__}: {exc}"
        lab.add(f"scanner.damage.{key}", f"Сканер видит порчу индекса: {title}", key in failed, area="source", sev="minor", cause="scanner-blind", expected=f"сработала проверка {key}", actual=got)
    a = dbdump.dump(ws / "poly")
    b = {k: list(v) for k, v in a.items()}
    b["functions"] = b["functions"][1:]
    lab.add("scanner.diff", "Сканер видит разницу двух индексов", set(dbdump.diff(a, b)) == {"functions"} and not dbdump.diff(a, a), area="source", sev="minor", cause="scanner-blind",
            expected="разница только в functions", actual=str(set(dbdump.diff(a, b))))
