"""Снимок базы индекса в виде, не зависящем от порядка вставки и номеров строк.

Служит двум проверкам: «точечное обновление = полная пересборка» и внутренняя
целостность таблиц. Базу открываем только на чтение, из копии.
"""

from __future__ import annotations

import shutil
import sqlite3
import tempfile
import unicodedata
from pathlib import Path

# Столбцы, которые законно отличаются между двумя сборками одного содержимого.
VOLATILE = {"id", "indexed_at", "updated_at", "mtime", "content_blob", "file_id"}
# Служебное состояние сборки, а не данные ответа.
SKIP_TABLES = {"index_state", "sqlite_sequence", "embedding_meta", "sqlite_stat1", "sqlite_stat4",
               "module_variable_state"}


def open_copy(repo: Path) -> tuple[sqlite3.Connection, Path]:
    """Открыть копию базы вместе с журналом WAL: сама база занята демоном."""
    src = repo / ".code-index"
    tmp = Path(tempfile.mkdtemp(prefix="cimap-db-"))
    for name in ("index.db", "index.db-wal"):
        if (src / name).is_file():
            shutil.copy2(src / name, tmp / name)
    if not (tmp / "index.db").is_file():
        shutil.rmtree(tmp, ignore_errors=True)
        raise FileNotFoundError(f"нет базы {src / 'index.db'}")
    conn = sqlite3.connect(tmp / "index.db")
    conn.text_factory = lambda b: b.decode("utf-8", "replace")
    # Индексы базы построены по функции самого сервера; без неё SQLite не проверит целостность.
    conn.create_function("unicode_nfc", 1, lambda s: unicodedata.normalize("NFC", s) if isinstance(s, str) else s, deterministic=True)
    return conn, tmp


def close_copy(conn: sqlite3.Connection, tmp: Path) -> None:
    conn.close()
    shutil.rmtree(tmp, ignore_errors=True)


def tables(conn: sqlite3.Connection) -> dict[str, dict]:
    """Все таблицы: {имя: {kind: table|fts|shadow, columns: [...]}}."""
    rows = conn.execute("SELECT name, sql FROM sqlite_master WHERE type='table'").fetchall()
    virtual = {n for n, s in rows if s and "VIRTUAL TABLE" in s.upper()}
    out = {}
    for name, _sql in rows:
        if name.startswith("sqlite_"):
            continue
        shadow = any(name.startswith(v + "_") and name[len(v) + 1:] in
                     {"data", "idx", "content", "docsize", "config"} for v in virtual)
        try:
            cols = [r[1] for r in conn.execute(f'PRAGMA table_info("{name}")')]
        except sqlite3.Error:
            cols = []
        out[name] = {"kind": "fts" if name in virtual else "shadow" if shadow else "table", "columns": cols}
    return out


def dump(repo: Path) -> dict[str, list[str]]:
    """{таблица: отсортированные строки без служебных столбцов}, file_id → path."""
    conn, tmp = open_copy(repo)
    try:
        info = tables(conn)
        paths = dict(conn.execute("SELECT id, path FROM files"))
        out: dict[str, list[str]] = {}
        for name, meta in info.items():
            if meta["kind"] != "table" or name in SKIP_TABLES:
                continue
            cols = meta["columns"]
            keep = [c for c in cols if c not in VOLATILE]
            sel = keep + (["file_id"] if "file_id" in cols else [])
            if not sel:
                continue
            quoted = ", ".join(f'"{c}"' for c in sel)
            rows = []
            for row in conn.execute(f'SELECT {quoted} FROM "{name}"'):
                vals = list(row)
                if "file_id" in cols:
                    vals[-1] = "file:" + str(paths.get(vals[-1], f"НЕТ ФАЙЛА id={vals[-1]}"))
                rows.append(" ¦ ".join(f"{c}={v!r}" for c, v in zip(sel, vals)))
            out[name] = sorted(rows)
        return out
    finally:
        close_copy(conn, tmp)


def diff(a: dict[str, list[str]], b: dict[str, list[str]]) -> dict[str, dict[str, list[str]]]:
    """Построчная разница снимков: {таблица: {only_a: [...], only_b: [...]}}."""
    from collections import Counter
    out = {}
    for name in sorted(set(a) | set(b)):
        ca, cb = Counter(a.get(name, [])), Counter(b.get(name, []))
        if ca != cb:
            out[name] = {"only_a": sorted((ca - cb).elements()), "only_b": sorted((cb - ca).elements())}
    return out
