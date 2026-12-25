"""Находки разбора исходников в виде проверок: параметр не читается, ошибка собрана строкой, нет тестов."""

from __future__ import annotations

from typing import Any

from .lab import Lab


def run(lab: Lab, st: dict[str, Any]) -> None:
    live = set(lab.schema)
    for name, t in st["tools"].items():
        if live and name not in live:
            lab.add(f"{name}.live", "Инструмент из исходников есть у сервера", False, tool=name, area="tool", sev="crit", cause="tool-gone", at=ref(t["handler"]),
                    expected=f"{name} в ответе tools/list", actual="сервер его не объявляет")
            continue
        for p, i in t["params"].items():
            lab.add(f"{name}.{p}.read", f"Параметр {p} читается в коде", i["read"], tool=name, param=p, area="source", sev="major", cause="param-ignored",
                    at=i["at"] or i["declared"], expected="обработчик обращается к полю параметра",
                    actual=f"поле объявлено ({i['declared']}), но обработчик {t['handler']['name']} ({ref(t['handler'])}) его не читает")
        lab.add(f"{name}.tests", "Инструмент упомянут в тестах", t["tests"] + t["ext_tests"] > 0, tool=name, area="source", sev="minor", cause="no-tests", at=ref(t["handler"]),
                expected="хотя бы один тест", actual="имени инструмента нет ни в тестах Rust, ни в tests/")
        lab.add(f"{name}.docs", "Инструмент описан в документации", bool(t["docs"]), tool=name, area="source", sev="minor", cause="no-docs", at=ref(t["handler"]),
                expected="упоминание в README или docs/", actual="имени инструмента нет ни в одном .md")
    for name in sorted(live - set(st["tools"])):
        lab.add(f"{name}.source", "Инструмент найден в исходниках", None, tool=name, area="source", sev="minor", cause="no-coverage",
                expected="#[tool] или impl IndexTool", actual="объявление не найдено: связи с кодом и таблицами на карте не будет")
    by_func: dict[tuple[str, str], list[dict]] = {}
    for e in st["raw_errors"]:
        by_func.setdefault((e["file"], e["func"]), []).append(e)
    owners: dict[str, str] = {}
    for name, t in st["tools"].items():
        for at in t["raw_errors"]:
            owners.setdefault(at, name)
    for (file, func), items in sorted(by_func.items()):
        at = f"{file}:{items[0]['line']}"
        lab.add(f"static.raw_error.{file.split('/')[-1]}.{func}", f"Ошибка в {func} собирается через serde_json", False, tool=owners.get(at), area="source", sev="minor",
                cause="raw-error-json", at=at, expected="serde_json::json!({\"error\": …}), кавычки экранируются",
                actual="format! со строкой: " + "; ".join(f"строка {e['line']}: {e['text']}" for e in items[:4]))
    miss = st["acceptance_missing"]
    lab.add("static.acceptance", "Приёмочный тест знает все инструменты", not miss, area="source", sev="minor", cause="static-acceptance", at="tests/mcp_full_acceptance.py:1",
            expected="список инструментов в tests/mcp_full_acceptance.py совпадает с tools/list", actual="не хватает: " + ", ".join(miss))
    for name, t in st["tables"].items():
        if name in ("embedding_meta",):
            continue
        lab.add(f"static.table.{name}", f"Таблицу {name} кто-то заполняет", bool(t["writers"]), area="source", sev="minor", cause="table-unused", table=name, at=f"{t['file']}:{t['line']}",
                expected="есть INSERT в коде", actual="в исходниках нет записи в эту таблицу")


def ref(f: dict[str, Any]) -> str:
    return f"{f['file']}:{f['line']}"
