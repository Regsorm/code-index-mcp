"""Подготовка стенда: эталонные репозитории + демон + serve."""

from __future__ import annotations

import sqlite3
import time
from pathlib import Path
from typing import Any

from . import dbdump
from . import fixtures as f
from . import hard as h
from .server import Stand

FTS_BASE = {"fts_functions": "functions", "fts_classes": "classes", "fts_procedure_enrichment": "procedure_enrichment", "fts_text_files": "text_contents"}


def build(binary: Path, ws: Path) -> Stand:
    ws.mkdir(parents=True, exist_ok=True)
    f.write_all(ws / "poly", f.poly_files())
    f.write_all(ws / "cfg", f.bsl_cfg_files())
    f.write_all(ws / "edt", f.bsl_edt_files())
    f.write_all(ws / "tricky", f.tricky_files())
    f.write_all(ws / "hard", h.hard_files())
    (ws / "hard" / h.CP1251_PATH).write_bytes(h.CP1251_BYTES)
    f.make_git_repo(ws / "git")
    f.make_git_bsl(ws / "gitbsl")
    repos: list[dict[str, Any]] = [
        {"alias": "poly", "path": ws / "poly", "language": "python"},
        {"alias": "cfg", "path": ws / "cfg", "language": "bsl"},
        {"alias": "edt", "path": ws / "edt", "language": "bsl"},
        {"alias": "tricky", "path": ws / "tricky", "language": "bsl"},
        {"alias": "hard", "path": ws / "hard", "language": "python"},
        {"alias": "git", "path": ws / "git", "language": "python", "git": True},
        {"alias": "gitbsl", "path": ws / "gitbsl", "language": "bsl", "git": True},
    ]
    return Stand(binary, ws, repos)


def complete(repo: Path, bsl: bool) -> bool:
    """Достроены ли полнотекстовый поиск и надстройка 1С."""
    try:
        conn, tmp = dbdump.open_copy(repo)
    except (OSError, sqlite3.Error):
        return False
    try:
        info = dbdump.tables(conn)
        for fts, base in FTS_BASE.items():
            if fts in info and base in info:
                own = f"{fts}_docsize" if f"{fts}_docsize" in info else fts
                a, b = (conn.execute(f'SELECT COUNT(*) FROM "{t}"').fetchone()[0] for t in (own, base))
                if a != b:
                    return False
        return not bsl or conn.execute("SELECT COUNT(*) FROM index_state WHERE key = 'extras_build_complete' AND value = '1'").fetchone()[0] == 1
    except sqlite3.Error:
        return False
    finally:
        dbdump.close_copy(conn, tmp)


def settle(stand: Stand, timeout: float = 20.0) -> None:
    """Демон называет репозиторий готовым раньше, чем достроит поиск и надстройку. Ждём и их:
    иначе ответ зависит от того, кто успел первым. Не дождались - проверки покажут, чего нет."""
    deadline = time.monotonic() + timeout
    left = list(stand.repos)
    while left and time.monotonic() < deadline:
        left = [r for r in left if not complete(Path(r["path"]), r["language"] == "bsl")]
        if left:
            time.sleep(0.3)
