#!/usr/bin/env python3
"""Карта code-index-mcp: что отвалилось в инструментах, параметрах, ответах и индексах.

  python scan.py                                   последний выпуск против предыдущего
  python scan.py --release 1.27.0 --baseline 1.26.0
  python scan.py --binary target/release/bsl-indexer --source . --baseline 1.27.0

Код возврата: 0 - ничего не отвалилось, 1 - отвалилось, 2 - сервер упал,
3 - ничего не отвалилось, но проверено не всё (прошлый выпуск не скачался), 4 - сбой сканера.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import signal
import sys
import tempfile
import time
import traceback
import urllib.error
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

if sys.version_info < (3, 9):
    sys.exit("Нужен Python 3.9 или новее.")

from cimap import checks, index_checks, release, report, selftest, stands, static_checks, static_scan, whole
from cimap.lab import Lab
from cimap.server import McpClient, remove, tail

HERE = Path(__file__).resolve().parent
LIMIT = 600 if os.environ.get("GITHUB_ACTIONS") else 1800  # секунд на прогон. Задача в GitHub Actions живёт 45 минут вместе со сборкой, а прогонов до трёх


def known() -> list[dict]:
    return json.loads((HERE / "known_issues.json").read_text(encoding="utf-8"))


def accepted() -> list[dict]:
    """Намеренные изменения. Запись действует, пока сравниваем с версией baseline, потом её можно удалить."""
    out = json.loads((HERE / "accepted_changes.json").read_text(encoding="utf-8"))
    for n, e in enumerate(out, 1):
        if not all(isinstance(e.get(k), str) and e[k].strip() for k in ("id", "baseline", "reason")):
            raise SystemExit(f"accepted_changes.json, запись {n}: нужны id, baseline и reason")
    return out


def scan(binary: Path, source: Path | None, version: str, keep: bool) -> dict:
    started = time.monotonic()
    McpClient.until = started + LIMIT
    tempfile.tempdir = None
    ws = Path(tempfile.mkdtemp(prefix="cimap-")).resolve()
    tempfile.tempdir = str(ws)  # копии баз лежат там же и удаляются вместе со стендом
    line = release.binary_version(binary)
    print(f"Проверяю {line} ({binary})")
    try:
        stand = stands.build(binary, ws / "stand")
        lab = Lab("", [], known())
        with ThreadPoolExecutor(6) as pool:
            jobs = [pool.submit(index_checks.incremental, lab, binary, ws / f"incr_{k}", k) for k in ("poly", "cfg", "edt")]
            jobs.append(pool.submit(index_checks.crashes, lab, binary, ws / "crash"))
            parsed = pool.submit(static_scan.Project, source) if source else None
            try:
                with stand:
                    stands.settle(stand)
                    lab.url = f"http://127.0.0.1:{stand.port}/mcp"
                    lab.hung, lab.dead = stand.kill, stand.alive
                    lab.schema = {t["name"]: t for t in stand.client.list_tools()}
                    if not lab.schema:
                        raise RuntimeError("в ответе tools/list нет ни одного инструмента")
                    checks.run(lab, ws / "stand")
                    index_checks.run_static(lab, ws / "stand")
                    checks.guard(lab, lambda: whole.counts(lab))
                    checks.guard(lab, lambda: selftest.run(lab, ws / "stand"))
                    dead = stand.alive()
                    lab.add("server.alive", "Сервер и демон пережили все вызовы", not dead, area="tool", sev="crit", cause="server-down", expected="оба процесса работают",
                            actual=f"упали: {dead}\n" + "\n".join(tail(ws / "stand" / f"{d}.log", 12) for d in dead))
            except Exception as exc:  # noqa: BLE001 - сами проверки под guard, сюда доходит только запуск и ответ не той формы
                lab.add("server.start", "Сервер запускается и индексирует эталонные репозитории", False, area="tool", sev="crit", cause="server-down", expected="все репозитории готовы", actual=f"{type(exc).__name__}: {exc}")
            static = {"tools": {}, "tables": {}, "raw_errors": [], "acceptance_missing": []}

            def sources() -> None:
                static.update(static_scan.scan(source, {n: list(lab.params(n)) for n in lab.schema}, parsed.result()))
                static_checks.run(lab, static)
            if parsed:
                checks.guard(lab, sources, "source")
            for j in jobs:
                checks.guard(lab, j.result)
            lab.add("server.edits", "Сервер и демон пережили правку файлов", not lab.fallen, area="tool", sev="crit", cause="server-down", expected="оба процесса работают", actual="\n".join(lab.fallen))
        return report.build(lab, static, ws / "stand", version, line, time.monotonic() - started)
    finally:
        if keep:
            print(f"Стенд сохранён: {ws}")
        else:
            remove(ws)


def by_version(version: str, args: argparse.Namespace) -> dict:
    """Отчёт версии: готовый из results или новый прогон."""
    path = args.out / version / "report.json"
    if path.is_file() and not args.fresh:
        rep = json.loads(path.read_text(encoding="utf-8"))
        if not report.cut(rep):  # оборванный отчёт не годится: сравнивать пришлось бы с пустотой
            return rep
    binary, source = release.get(version, args.cache)
    started = time.monotonic()
    rep = scan(binary, source, version, args.keep)
    if report.cut(rep) and time.monotonic() - started < LIMIT / 4:  # сбой бывает разовым; зависшую версию второй раз не ждём
        rep = scan(binary, source, version, args.keep)
    save(rep, None, args.out / version)
    return rep


def save(rep: dict, diff: dict | None, folder: Path) -> list[Path]:
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "report.json").write_text(json.dumps(rep, ensure_ascii=False, separators=(",", ":")), encoding="utf-8")
    (folder / "summary.txt").write_text(report.summary(rep, diff) + "\n", encoding="utf-8")
    report.html(rep, diff, folder / "map.html")
    return report.drafts(rep, diff, folder / "new_issues")


def stops(rep: dict, base: dict | None, diff: dict | None, accept: list[dict]) -> tuple[list[str], dict[str, str]]:
    """Из-за чего выпуск нельзя публиковать: (сервер упал, {id: что не так}). Итог остаётся в rep["verdict"].

    Проверки исходного кода не в счёт: они зависят от того, как написан код, а не от ответов."""
    was = {c["id"]: c["status"] for c in base["checks"]} if base else {}
    by = {c["id"]: c for c in rep["checks"]}
    down = [i for i in report.SERVER if by.get(i, {}).get("status") == "fail"]  # и если прошлая версия упала так же: проверить сборку не вышло
    found = [(c["id"], f"проверка сломалась на ответе, {c['actual']}") for c in rep["checks"]
             if c["cause"] == "scanner-crash" and c["status"] == "fail" and c["area"] != "source" and c["id"] not in was and not down]
    if diff and "server.start" not in down:  # не запустился: остальное только следствие
        found += [(i, "работало и перестало") for i in diff["regressed"] if by[i]["area"] != "source" and i not in down]
        found += [(s["id"], s["what"]) for s in diff["schema"] if s["bad"]]
        found += [(f["id"], "поля больше нет в ответах") for f in diff["fields"]]
        if not down:  # после падения не выполнилось почти всё, причина уже названа
            found += [(c["id"], "проверка раньше проходила, а теперь не выполнилась") for c in diff["vanished"]]
    why: dict[str, str] = {}
    for i, text in found:
        why[i] = f"{why[i]}; {text}" if i in why else text
    old = diff["old"].removesuffix("-local") if diff else None
    fine = {e["id"]: e["reason"] for e in accept if e["baseline"] == old and e["id"] in why}
    why = {i: text for i, text in why.items() if i not in fine}
    rep["verdict"] = {"down": down, "stops": why, "accepted": fine}
    return down, why


def previous(args: argparse.Namespace, number: str) -> dict:
    """Отчёт версии, с которой сравниваем."""
    if args.baseline and args.baseline.endswith(".json"):
        return json.loads(Path(args.baseline).read_text(encoding="utf-8"))
    prev = (args.baseline or "").lstrip("v") or release.latest(before=number or None, same=bool(args.binary) and not args.publish)
    if not prev:
        raise release.Unavailable(f"Нет выпуска раньше {number}")
    return by_version(prev, args)


def main() -> int:
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))  # чтобы убрать за собой и при отмене прогона
    for s in (sys.stdout, sys.stderr):
        s.reconfigure(encoding="utf-8", errors="replace")
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--release", metavar="X.Y.Z", help="версия выпуска; по умолчанию последняя")
    ap.add_argument("--binary", type=Path, help="своя сборка bsl-indexer вместо выпуска")
    ap.add_argument("--publish", action="store_true", help="сборка для выпуска: сравнить с предыдущим, даже если выпуск с этим номером уже вышел")
    ap.add_argument("--source", type=Path, help="исходники этой сборки: корень репозитория с папкой crates")
    ap.add_argument("--baseline", metavar="X.Y.Z|report.json|no", help="с чем сравнить; по умолчанию прошлый выпуск, no — не сравнивать")
    ap.add_argument("--out", type=Path, default=HERE / "results", help="папка отчётов")
    ap.add_argument("--cache", type=Path, default=HERE / "cache", help="папка скачанных выпусков")
    ap.add_argument("--fresh", action="store_true", help="прогнать прошлую версию заново, даже если её отчёт уже есть")
    ap.add_argument("--keep", action="store_true", help="не удалять временный стенд")
    args = ap.parse_args()
    args.out, args.cache = args.out.resolve(), args.cache.resolve()
    accept = accepted()
    if args.baseline and args.baseline.endswith(".json") and not Path(args.baseline).is_file():
        ap.error(f"нет файла {args.baseline}")

    if args.binary:
        if not args.binary.is_file():
            ap.error(f"нет файла {args.binary}")
        if args.source and not (args.source / "crates").is_dir():
            ap.error(f"в {args.source} нет папки crates")
        binary, source = args.binary.resolve(), args.source.resolve() if args.source else None
        found = re.search(r"\d+\.\d+\.\d+", release.binary_version(binary))
        number = found.group() if found else ""  # версию не назвала: сравниваем с последним выпуском
        version = (number or "0.0.0") + "-local"
    else:
        number = version = (args.release or release.latest()).lstrip("v")
        binary, source = release.get(version, args.cache)

    rep = scan(binary, source, version, args.keep)  # раньше базы: упавшую сборку видно и без сравнения
    base, gaps = None, []
    if args.baseline != "no":
        try:
            base = previous(args, number)
        except (release.Unavailable, urllib.error.HTTPError) as exc:
            failed = sum(c["status"] == "fail" for c in rep["checks"])
            gaps.append(f"Сравнить не с чем, новые сбои не отличить от прежних. Всего не прошло проверок: {failed}. {exc}")
    diff = report.compare(rep, base) if base else None
    down, broken = stops(rep, base, diff, accept)
    if down or broken or report.cut(rep):
        print(f"Не прошло то, что проходило раньше: {len(down) + len(broken)}." if down or broken else f"Сравнение неполное: {'; '.join(report.cut(rep))}.", "Проверяю ещё раз, чтобы отсеять случайность.")
        again = scan(binary, source, version, args.keep)
        down_again, broken_again = stops(again, base, report.compare(again, base) if base else None, accept)
        once: dict[str, str] = {}
        if down and not down_again:
            rep, again = again, rep  # показываем прогон, который дошёл до конца
        if down or down_again:
            report.crashed(rep, again)  # по оборванному прогону остальное не перепроверить
        else:
            once = {**broken_again, **broken}
            report.confirm(rep, again, base)
        diff = report.compare(rep, base) if base else None
        down, broken = stops(rep, base, diff, accept)
        rep["verdict"]["unstable"] = {i: text for i, text in once.items() if i not in broken}
    gaps += [("Не прошла самопроверка сканера: " if report.blind(c) else "") + f"{c['title']}. {c['actual']}" for c in rep["checks"] if (report.blind(c) or c["cause"] == "scanner-crash") and c["status"] == "fail"]
    if base and report.cut(base):
        gaps.append(f"Отчёт прошлой версии {base['version']} неполный, сравнению с ним верить нельзя. Не прошло: {'; '.join(report.cut(base))}")
    rep["gaps"] = gaps
    new = save(rep, diff, args.out / version)
    print()
    print(report.summary(rep, diff))
    print(f"\nКарта: {args.out / version / 'map.html'}")
    if new:
        print(f"Черновики issue по новым причинам ({len(new)}): {args.out / version / 'new_issues'}")
    return 2 if down else 1 if broken else 3 if gaps else 0


if __name__ == "__main__":
    try:
        code = main()
    except SystemExit as exc:
        if isinstance(exc.code, str):
            print(exc.code, file=sys.stderr)
        elif exc.code != 2:  # с кодом 2 argparse выходит при ошибке в ключах, а здесь 2 - упавший сервер
            raise
        code = 4
    except release.Unavailable as exc:  # не скачалась сама проверяемая версия
        print(exc, file=sys.stderr)
        code = 4
    except Exception:  # noqa: BLE001 - код 1 значит «отвалилось», сбой сканера с ним путать нельзя
        traceback.print_exc()
        code = 4
    sys.exit(code)
