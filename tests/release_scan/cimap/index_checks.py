"""Проверки индекса: содержимое таблиц, целостность, частичное обновление против полной пересборки."""

from __future__ import annotations

import json
import re
import shutil
import sqlite3
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path
from typing import Any, Callable

from . import dbdump
from . import fixtures as f
from . import hard as h
from .checks import guard
from .lab import Lab
from .server import Down, Stand, run_cli, tail
from .stands import FTS_BASE


def q(conn: sqlite3.Connection, sql: str, *args: Any) -> list[tuple]:
    return conn.execute(sql, args).fetchall()


class Db:
    """Копия базы репозитория на время проверки."""

    def __init__(self, repo: Path):
        self.repo = repo

    def __enter__(self) -> sqlite3.Connection:
        self.conn, self.tmp = dbdump.open_copy(self.repo)
        return self.conn

    def __exit__(self, *exc) -> None:
        dbdump.close_copy(self.conn, self.tmp)


def run_static(lab: Lab, ws: Path) -> None:
    """Проверки по готовым базам стенда."""
    guard(lab, lambda: languages(lab, ws / "poly"))
    guard(lab, lambda: traps(lab, ws / "hard"))
    for fmt in ("cfg", "edt"):
        guard(lab, lambda: metadata(lab, ws / fmt, fmt))
    guard(lab, lambda: parity(lab, ws))
    for alias in ("poly", "cfg", "edt", "tricky", "hard", "gitbsl"):
        guard(lab, lambda: integrity(lab, ws / alias, alias))


# ─────────────────────────── языки: функции, типы, вызовы, импорты ──────────

def imported(rows: list[tuple], what: str) -> bool:
    """Модуль записан целиком: сам, в скобках #include или парой «модуль + имя»."""
    forms = {what, f"<{what}>", f'"{what}"'}
    return any(m in forms or (m and n and what in (f"{m}.{n}", f"{m}::{n}")) for m, n in rows)


def languages(lab: Lab, repo: Path) -> None:
    with Db(repo) as c:
        for lang, s in f.POLY.items():
            text = s["text"].split("\n")
            fid = q(c, "SELECT id, language, lines_total FROM files WHERE path = ?", s["path"])

            def add(kind: str, table: str, ok: bool, expected: Any, actual: Any) -> None:
                lab.add(f"index.{lang}.{kind}", f"{lang}: {kind}", ok, area="index", sev="crit" if kind in ("файл", "функции", "типы") else "major",
                        cause=f"parser-{lang}", table=table, lang=lang, expected=str(expected), actual=str(actual))
            add("файл", "files", bool(fid) and fid[0][1:] == (lang, s["text"].count("\n")), f"{s['path']}: язык {lang}, строк {s['text'].count(chr(10))}", fid)
            if not fid:
                continue
            i = fid[0][0]
            if "alpha" in s:
                rows = {n: (a, b) for n, a, b in q(c, "SELECT name, line_start, line_end FROM functions WHERE file_id = ?", i)}
                want = {s["alpha"], s["beta"], s["method"]}
                add("функции", "functions", set(rows) == want, sorted(want), sorted(rows))
                bad = [n for n, (a, b) in rows.items() if not (1 <= a <= b <= len(text) and re.search(rf"\b{re.escape(n)}\b", "\n".join(text[a - 1:b])))]
                add("строки функций", "functions", not bad, "имя функции лежит в её диапазоне строк", f"неверный диапазон: {bad}")
                calls = {(a, b) for a, b in q(c, "SELECT caller, callee FROM calls WHERE file_id = ?", i)}
                need = {(s["alpha"], s["beta"]), (s["method"], s["alpha"])}
                add("вызовы", "calls", need <= {(a, b.split(".")[-1]) for a, b in calls}, sorted(need), sorted(calls))
            cl = dict(q(c, "SELECT name, bases FROM classes WHERE file_id = ?", i))
            add("типы", "classes", s["cls"] in cl, s["cls"], sorted(cl))
            if s.get("base"):
                add("базовые типы", "classes", s["base"] in (cl.get(s["cls"]) or ""), f"{s['cls']}: {s['base']}", cl.get(s["cls"]))
            imps = q(c, "SELECT module, name FROM imports WHERE file_id = ?", i)
            add("импорты", "imports", imported(imps, s["import"]), f"module = {s['import']}", imps)
            if s.get("var"):
                vs = [v for v, in q(c, "SELECT name FROM variables WHERE file_id = ?", i)]
                add("переменные", "variables", s["var"] in vs, s["var"], vs)


def traps(lab: Lab, repo: Path) -> None:
    with Db(repo) as c:
        for lang, path, text, checks in h.HARD:
            row = q(c, "SELECT id FROM files WHERE path = ?", path)
            if not row:
                lab.add(f"trap.{lang}.file", f"{lang}: файл в индексе", False, area="index", sev="crit", cause=f"parser-{lang}", table="files", lang=lang, expected=path, actual="файла нет")
                continue
            i = row[0][0]
            funcs = {n: (a, s) for n, a, s in q(c, "SELECT name, args, is_async FROM functions WHERE file_id = ?", i)}
            cls = dict(q(c, "SELECT name, bases FROM classes WHERE file_id = ?", i))
            calls = q(c, "SELECT caller, callee FROM calls WHERE file_id = ?", i)
            imps = q(c, "SELECT module, name FROM imports WHERE file_id = ?", i)
            for kind, arg, title in checks:
                table, ok, actual = "functions", False, ""
                key = arg if isinstance(arg, str) else str(arg[0])
                if kind == "func":
                    ok, actual = arg in funcs, sorted(funcs)
                elif kind == "nofunc":
                    ok, actual = arg not in funcs, sorted(funcs)
                elif kind == "async":
                    ok, actual = bool(funcs.get(arg, (0, 0))[1]), funcs.get(arg)
                elif kind == "args":
                    ok, actual = arg[1] in (funcs.get(arg[0], ("",))[0] or ""), funcs.get(arg[0])
                elif kind == "class":
                    table, ok, actual = "classes", arg in cls, sorted(cls)
                elif kind == "bases":
                    table, ok, actual = "classes", all(w in (cls.get(arg[0]) or "") for w in arg[1]), cls.get(arg[0], "типа нет в индексе")
                elif kind == "nobase":
                    table, ok, actual = "classes", arg[1] not in (cls.get(arg[0]) or ""), cls.get(arg[0])
                elif kind in ("call", "nocall"):
                    have = any(a == arg[0] and re.split(r"\.|::|->", b)[-1] == arg[1] for a, b in calls)
                    table, ok, actual = "calls", have == (kind == "call"), [b for a, b in calls if a == arg[0]]
                    key = f"{arg[0]}-{arg[1]}"
                elif kind == "import":
                    table, ok, actual = "imports", imported(imps, arg), imps
                want = {"func": f"функция {arg}", "nofunc": f"функции {arg} в коде нет", "async": f"{arg}: is_async = 1", "args": f"args содержит «{arg[1]}»" if kind == "args" else "",
                        "class": f"тип {arg}", "bases": f"{arg[0]}: {', '.join(arg[1])}" if kind == "bases" else "", "nobase": f"без «{arg[1]}»" if kind == "nobase" else "",
                        "call": f"вызов {arg[0]} → {arg[1]}", "nocall": f"вызова {arg[0]} → {arg[1]} нет", "import": f"module = {arg}"}[kind]
                line = next((ln.strip() for ln in text.split("\n") if key.split("-")[-1] in ln), "")
                lab.add(f"trap.{lang}.{kind}.{key}", f"{lang}: {title}", ok, area="index", sev="major", cause=f"parser-{lang}", table=table, lang=lang,
                        expected=want, actual=f"в индексе: {actual}", call={"code": line[:200]})
        v = q(c, "SELECT COUNT(*) FROM file_parse_issues")[0][0] if q(c, "SELECT 1 FROM sqlite_master WHERE name = 'file_parse_issues'") else 0
        lab.add("trap.parse_issues", "Разбор каверзных файлов без ошибок", v == 0, area="index", sev="minor", cause="parse-issues", table="file_parse_issues", expected="0 записей", actual=str(v))


# ─────────────────────────── метаданные 1С ──────────────────────────────────

def expected_links() -> set[tuple[str, str, str]]:
    """(откуда, реквизит, куда) по модели эталона."""
    pref = {"CatalogRef": "Catalog", "EnumRef": "Enum", "DocumentRef": "Document"}
    out = set()
    for o in f.OBJECTS:
        name = f"{o['t']}.{o['n']}"
        fields = [(n, t) for key in ("attrs", "dims", "res") for n, t in o.get(key, [])]
        fields += [(f"{tab}.{n}", t) for tab, fs in o.get("tabs", []) for n, t in fs]
        out |= {(name, n, f"{pref[t.split('.')[0]]}.{t.split('.')[1]}") for n, t in fields if "." in t}
        out |= {(name, "", x) for x in o.get("owners", [])}
    return out


def metadata(lab: Lab, repo: Path, fmt: str) -> None:
    title = {"cfg": "Конфигуратор", "edt": "EDT"}[fmt]
    with Db(repo) as c:
        have = {t for t, in q(c, "SELECT name FROM sqlite_master WHERE type = 'table'")}

        def add(table: str, what: str, sql: str, want: set, sev: str = "crit") -> None:
            if table not in have:
                lab.add(f"index.{fmt}.{table}.{what}", f"{title}: {table}", False, area="index", sev="crit", cause="table-gone", table=table, lang=fmt,
                        expected="таблица есть", actual="таблицы нет в базе")
                return
            try:
                got: Any = set(q(c, sql))
            except sqlite3.Error as exc:
                got = {f"ошибка SQL: {exc}"}
            lab.add(f"index.{fmt}.{table}.{what}", f"{title}: {table} — {what}", got == want, area="index", sev=sev, cause=f"index-{table}", table=table, lang=fmt,
                    expected=f"{len(want)} записей: {sorted(map(str, want - got))[:4]}", actual=f"{len(got)} записей, лишние: {sorted(map(str, got - want))[:4]}")

        objs = {(f"{o['t']}.{o['n']}", o["t"], o["n"]) for o in f.OBJECTS} | {(f"CommonModule.{m}", "CommonModule", m) for m in f.MODULES}
        objs |= {(f"EventSubscription.{s[0]}", "EventSubscription", s[0]) for s in f.SUBSCRIPTIONS} | {(f"Role.{r}", "Role", r) for r in f.ROLES}
        add("metadata_objects", "объекты", "SELECT full_name, meta_type, name FROM metadata_objects WHERE full_name NOT LIKE '%.Template.%'", objs)
        add("metadata_objects", "синонимы", "SELECT full_name, synonym FROM metadata_objects WHERE meta_type IN ('Catalog','Document','Enum','Report','AccumulationRegister','InformationRegister') AND full_name NOT LIKE '%.Template.%'",
            {(f"{o['t']}.{o['n']}", o["s"]) for o in f.OBJECTS}, "major")
        add("data_links", "ссылки реквизитов", "SELECT from_object, from_path, to_object FROM data_links WHERE link_kind NOT IN ('recorder') AND to_object NOT LIKE '%Template%' AND link_kind NOT LIKE 'dcs%'", expected_links())
        add("data_links", "движения", "SELECT from_object, to_object FROM data_links WHERE link_kind = 'recorder'", {(f"{o['t']}.{o['n']}", r) for o in f.OBJECTS for r in o.get("records", [])})
        add("metadata_forms", "формы", "SELECT form_name FROM metadata_forms", {(o["form"],) for o in f.OBJECTS if o.get("form")})
        add("event_subscriptions", "подписки", "SELECT name, handler_module || '.' || handler_proc FROM event_subscriptions", {(s[0], "CommonModule." + s[3]) for s in f.SUBSCRIPTIONS})
        add("role_rights", "разрешения", "SELECT role_name, object_name, right_name FROM role_rights", {(r, o, n) for r, os_ in f.ROLES.items() for o, rs in os_.items() for n, v in rs.items() if v})
        add("role_rights_details", "запреты", "SELECT role_name, object_name, right_name FROM role_rights_details WHERE granted = 0", {(r, o, n) for r, os_ in f.ROLES.items() for o, rs in os_.items() for n, v in rs.items() if not v})
        mods = {(m, "Module") for m in f.MODULES} | {("ЗаказКлиента", "ObjectModule"), ("ЗаказКлиента", "ManagerModule"), ("ЗаказКлиента", "FormModule")}
        add("metadata_modules", "модули", "SELECT CASE WHEN object_name LIKE '%.Form.%' THEN 'ЗаказКлиента' ELSE substr(object_name, instr(object_name, '.') + 1) END, module_type FROM metadata_modules", mods)
        procs = {n for text in [*f.MODULES.values(), f.M_ORDER_OBJECT, f.M_ORDER_MANAGER, f.M_ORDER_FORM] for n in re.findall(r"^(?:Процедура|Функция)\s+(\w+)", text, re.M)}
        add("functions", "процедуры", "SELECT name FROM functions", {(n,) for n in procs})
        exported = {(n,) for m in f.MODULES.values() for n in re.findall(r"^(?:Процедура|Функция)\s+(\w+)\([^)]*\)\s+Экспорт", m, re.M)}
        add("exported_procs", "экспорт общих модулей", "SELECT name FROM exported_procs WHERE kind = 'common'", exported, "major")
        edges = {("ОбработатьЗаказ", "СообщитьПользователю"), ("ОбработатьЗаказ", "РассчитатьСумму"), ("РассчитатьСумму", "ОкруглитьСумму"), ("ПередЗаписьюЗаказа", "ОбработатьЗаказ"),
                 ("ОбработкаПроведения", "ОбработатьЗаказ"), ("ПриОткрытии", "ОбновитьИтоги"), ("СкладПриИзменении", "ОбновитьИтоги"), ("ОбновитьИтоги", "РассчитатьСумму")}
        add("proc_call_graph", "прямые вызовы с адресом", "SELECT substr(caller_proc_key, instr(caller_proc_key, '::') + 2), substr(callee_proc_key, instr(callee_proc_key, '::') + 2) FROM proc_call_graph WHERE call_type = 'direct' AND callee_proc_key IS NOT NULL", edges)
        add("procedure_enrichment", "термы", "SELECT DISTINCT substr(proc_key, instr(proc_key, '::') + 2) FROM procedure_enrichment", {(n,) for n in procs}, "major")
        add("metadata_code_usages", "обращения в запросах", "SELECT object_ref FROM metadata_code_usages", {("Catalog.Контрагенты",), ("Document.ЗаказКлиента",)}, "major")
        add("dcs_schemas", "схемы компоновки", "SELECT owner_full_name FROM dcs_schemas", {("Report.АнализПродаж",)}, "major")
        add("dcs_datasets", "наборы данных", "SELECT data_set_name, kind FROM dcs_datasets", {("НаборПродажи", "query")}, "major")


def tidy(row: str) -> str:
    """Убрать из строки базы то, что законно зависит от формата выгрузки или порядка в XML."""
    row = re.sub(r"(content_hash|node_hash|source_mtime|content_file|line)=[^¦]*", "", row)
    row = re.sub(r"::source=[^' ¦]*", "", row)
    m = re.search(r"handlers_json='(\[.*?\])'", row)
    if m:
        try:
            items = sorted(json.dumps(x, ensure_ascii=False, sort_keys=True) for x in json.loads(m.group(1)))
            row = row.replace(m.group(1), str(items))
        except json.JSONDecodeError:
            pass
    return row


def parity(lab: Lab, ws: Path) -> None:
    from .checks import canon_paths
    a, b = dbdump.dump(ws / "cfg"), dbdump.dump(ws / "edt")
    # Раскладка файлов двух форматов разная по определению, поэтому таблицы файлов не сравниваются.
    skip = {"files", "file_contents", "text_contents", "classes", "variables", "exported_procs"}
    for t in sorted(set(a) | set(b)):
        if t in skip:
            continue
        norm = lambda rows: Counter(tidy(canon_paths(r)) for r in rows)  # noqa: E731
        x, y = norm(a.get(t, [])), norm(b.get(t, []))
        lab.add(f"index.parity.{t}", f"EDT = Конфигуратор: {t}", x == y, area="index", sev="minor", cause="edt-parity", table=t, lang="edt",
                expected="одинаковое содержимое таблицы для одной конфигурации",
                actual=f"только у Конфигуратора: {list((x - y).elements())[:2]}; только в EDT: {list((y - x).elements())[:2]}")


# ─────────────────────────── целостность базы ───────────────────────────────



def integrity_facts(conn: sqlite3.Connection, repo: Path | None) -> list[tuple[str, str | None, str, bool, str, str]]:
    """[(ключ, таблица, название, успех, ожидалось, получено)]"""
    out: list[tuple[str, str | None, str, bool, str, str]] = []
    try:
        res = conn.execute("PRAGMA integrity_check").fetchone()[0]
    except sqlite3.Error as exc:
        res = str(exc)
    out.append(("sqlite", None, "Файл базы цел", res == "ok", "ok", str(res)[:300]))
    info = dbdump.tables(conn)
    for t, meta in info.items():
        if meta["kind"] == "table" and "file_id" in meta["columns"]:
            n = conn.execute(f'SELECT COUNT(*) FROM "{t}" WHERE file_id NOT IN (SELECT id FROM files)').fetchone()[0]
            out.append((f"orphans.{t}", t, f"{t}: нет записей от удалённых файлов", n == 0, "0", f"{n} записей без файла"))
        if meta["kind"] == "fts":
            try:
                # rank=1 сверяет индекс с таблицей-источником, без него сверка поверхностная
                conn.execute(f'INSERT INTO "{t}"("{t}", rank) VALUES (\'integrity-check\', 1)')
                ok, got = True, "ok"
            except sqlite3.Error as exc:
                ok, got = False, str(exc)
            out.append((f"fts.{t}", t, f"{t}: поисковый индекс цел", ok, "ok", got))
            base = FTS_BASE.get(t)
            if base in info:
                own = f"{t}_docsize" if f"{t}_docsize" in info else t
                a, b = (conn.execute(f'SELECT COUNT(*) FROM "{x}"').fetchone()[0] for x in (own, base))
                out.append((f"ftscount.{t}", t, f"{t}: столько же записей, сколько в {base}", a == b, f"{b}", f"{a}"))
    for t in ("functions", "classes"):
        if t in info:
            n = conn.execute(f"SELECT COUNT(*) FROM {t} x JOIN files f ON f.id = x.file_id WHERE x.line_start < 1 OR x.line_end < x.line_start OR x.line_end > MAX(f.lines_total, 1)").fetchone()[0]
            out.append((f"ranges.{t}", t, f"{t}: строки в пределах файла", n == 0, "0", f"{n} записей за пределами файла"))
    if repo:
        disk = {p.relative_to(repo).as_posix(): p.stat().st_size for p in repo.rglob("*") if p.is_file() and not {".code-index", ".git"} & set(p.parts)}
        db = dict(conn.execute("SELECT path, file_size FROM files"))
        gone, wrong = sorted(set(db) - set(disk)), sorted(p for p in db if p in disk and db[p] != disk[p])
        out.append(("files", "files", "files: каждый файл есть на диске, размер верный", not gone and not wrong, "совпадение с диском", f"нет на диске: {gone[:3]}; другой размер: {wrong[:3]}"))
    return out


def integrity(lab: Lab, repo: Path, alias: str) -> None:
    with Db(repo) as c:
        for key, table, title, ok, want, got in integrity_facts(c, repo):
            lab.add(f"integrity.{alias}.{key}", f"{title} ({alias})", ok, area="index", sev="crit", cause="index-integrity", table=table, expected=want, actual=got)


# ─────────────────────────── частичное обновление = полная пересборка ───────

def ed(path: Path, old: str, new: str) -> None:
    text = path.read_text(encoding="utf-8")
    if old not in text:
        raise ValueError(f"в {path.name} нет «{old[:40]}»")
    f.write(path, text.replace(old, new))


def drop(r: Path, *names: str) -> None:
    for n in names:
        shutil.rmtree(r / n) if (r / n).is_dir() else (r / n).unlink()


def _restore(r: Path, files: dict[str, str], prefix: str) -> None:
    f.write_all(r, {k: v for k, v in files.items() if k.startswith(prefix)})


MOD = "CommonModules/РаботаСЗаказами/Ext/Module.bsl"
FORM = "Documents/ЗаказКлиента/Forms/ФормаДокумента"
SCENARIOS: dict[str, list[tuple[str, Callable[[Path], Any]]]] = {
    "poly": [
        ("правка тела функции", lambda r: ed(r / "src/py/sample.py", "value * 2", "value * 3")),
        ("переименование функции", lambda r: ed(r / "src/graph/chain_a.py", "step_three", "step_tri")),
        ("удаление файла", lambda r: drop(r, "src/graph/dup_right.py")),
        ("переименование файла", lambda r: (r / "src/js/sample.js").rename(r / "src/js/moved.js")),
        ("переименование каталога", lambda r: (r / "src/go").rename(r / "src/golang")),
        ("новый файл", lambda r: f.write(r / "src/new/n.py", "def brand_new():\n    return alpha_py(1)\n")),
        ("смена расширения текста", lambda r: (r / "docs/guide.md").rename(r / "docs/guide.txt")),
        ("файл стал пустым", lambda r: f.write(r / "src/c/sample.c", "")),
        ("неизвестное расширение", lambda r: (r / "src/rb/sample.rb").rename(r / "src/rb/sample.unknownext")),
    ],
    "cfg": [
        ("новый реквизит", lambda r: ed(r / "Catalogs/Склады.xml", "<ChildObjects></ChildObjects>", "<ChildObjects>" + f._cfg_field("Attribute", "Владелец", "CatalogRef.Контрагенты", "z") + "</ChildObjects>")),
        ("переименование процедуры", lambda r: ed(r / MOD, "ОкруглитьСумму", "ОкруглитьИтог")),
        ("снят Экспорт", lambda r: ed(r / MOD, "РассчитатьСумму(Количество, Цена) Экспорт", "РассчитатьСумму(Количество, Цена)")),
        ("права роли", lambda r: ed(r / "Roles/Менеджер/Ext/Rights.xml", "<name>Update</name><value>true", "<name>Update</name><value>false")),
        ("событие подписки", lambda r: ed(r / "EventSubscriptions/ПередЗаписьюЗаказа.xml", "BeforeWrite", "OnWrite")),
        ("обработчик формы", lambda r: ed(r / FORM / "Ext/Form.xml", 'name="OnOpen"', 'name="OnClose"')),
        ("запрос схемы компоновки", lambda r: ed(r / "Reports/АнализПродаж/Templates/ОсновнаяСхемаКомпоновкиДанных/Ext/Template.xml", "Документ.ЗаказКлиента", "Справочник.Склады")),
        ("удаление регистра", lambda r: (drop(r, "InformationRegisters/ЦеныНоменклатуры.xml"), ed(r / "Configuration.xml", "<InformationRegister>ЦеныНоменклатуры</InformationRegister>", ""))),
        ("удаление роли", lambda r: (drop(r, "Roles/Кладовщик.xml", "Roles/Кладовщик"), ed(r / "Configuration.xml", "<Role>Кладовщик</Role>", ""))),
        ("удаление модуля менеджера", lambda r: drop(r, "Documents/ЗаказКлиента/Ext/ManagerModule.bsl")),
        ("удаление общего модуля", lambda r: (drop(r, "CommonModules/ОбщегоНазначения.xml", "CommonModules/ОбщегоНазначения"), ed(r / "Configuration.xml", "<CommonModule>ОбщегоНазначения</CommonModule>", ""))),
        ("возврат общего модуля", lambda r: (_restore(r, f.bsl_cfg_files(), "CommonModules/ОбщегоНазначения"), ed(r / "Configuration.xml", "<CommonModule>РаботаСЗаказами</CommonModule>", "<CommonModule>РаботаСЗаказами</CommonModule><CommonModule>ОбщегоНазначения</CommonModule>"))),
    ],
    "edt": [
        ("новый реквизит", lambda r: ed(r / "src/Catalogs/Склады/Склады.mdo", "</mdclass:Catalog>", f._edt_field("attributes", "Владелец", "CatalogRef.Контрагенты", "z") + "</mdclass:Catalog>")),
        ("переименование процедуры", lambda r: ed(r / "src/CommonModules/РаботаСЗаказами/Module.bsl", "ОкруглитьСумму", "ОкруглитьИтог")),
        ("права роли", lambda r: ed(r / "src/Roles/Менеджер/Rights.rights", "<name>Update</name><value>true", "<name>Update</name><value>false")),
        ("событие подписки", lambda r: ed(r / "src/EventSubscriptions/ПередЗаписьюЗаказа/ПередЗаписьюЗаказа.mdo", "BeforeWrite", "OnWrite")),
        ("обработчик формы", lambda r: ed(r / "src" / FORM / "Form.form", "OnOpen", "OnClose")),
        ("запрос схемы компоновки", lambda r: ed(r / "src/Reports/АнализПродаж/Templates/ОсновнаяСхемаКомпоновкиДанных/Template.dcs", "Документ.ЗаказКлиента", "Справочник.Склады")),
        ("удаление регистра", lambda r: (drop(r, "src/InformationRegisters/ЦеныНоменклатуры"), ed(r / "src/Configuration/Configuration.mdo", "  <informationRegisters>InformationRegister.ЦеныНоменклатуры</informationRegisters>\n", ""))),
        ("удаление роли", lambda r: (drop(r, "src/Roles/Кладовщик"), ed(r / "src/Configuration/Configuration.mdo", "  <roles>Role.Кладовщик</roles>\n", ""))),
        ("удаление модуля менеджера", lambda r: drop(r, "src/Documents/ЗаказКлиента/ManagerModule.bsl")),
        ("удаление общего модуля", lambda r: (drop(r, "src/CommonModules/ОбщегоНазначения"), ed(r / "src/Configuration/Configuration.mdo", "  <commonModules>CommonModule.ОбщегоНазначения</commonModules>\n", ""))),
        ("возврат общего модуля", lambda r: (_restore(r, f.bsl_edt_files(), "src/CommonModules/ОбщегоНазначения"), ed(r / "src/Configuration/Configuration.mdo", "  <commonModules>CommonModule.РаботаСЗаказами</commonModules>\n", "  <commonModules>CommonModule.РаботаСЗаказами</commonModules>\n  <commonModules>CommonModule.ОбщегоНазначения</commonModules>\n"))),
    ],
}
FILES = {"poly": f.poly_files, "cfg": f.bsl_cfg_files, "edt": f.bsl_edt_files}


def full_dump(binary: Path, src: Path, work: Path, lang: str) -> dict[str, list[str]]:
    """Снимок базы после полной пересборки копии репозитория."""
    shutil.rmtree(work, ignore_errors=True)
    shutil.copytree(src, work / "repo", ignore=shutil.ignore_patterns(".code-index"))
    home = work / "home"
    home.mkdir()
    (home / "daemon.toml").write_text(f'[[paths]]\npath = {json.dumps(str(work / "repo"), ensure_ascii=False)}\nlanguage = "{lang}"\n', encoding="utf-8")
    r = run_cli(binary, ["index", str(work / "repo"), "--force"], home)
    if r.returncode != 0:
        raise RuntimeError(f"index --force: код {r.returncode}: {(r.stderr or r.stdout)[-400:]}")
    return dbdump.dump(work / "repo")


def incremental(lab: Lab, binary: Path, ws: Path, kind: str, wait: float = 30.0) -> None:
    """Правим файл при работающем демоне и сверяем базу с полной пересборкой."""
    repo, lang = ws / kind, "python" if kind == "poly" else "bsl"
    shutil.rmtree(ws, ignore_errors=True)
    f.write_all(repo, FILES[kind]())
    broken: set[str] = set()   # расхождения прошлого шага не приписываем следующему
    try:
        st = Stand(binary, ws, [{"alias": kind, "path": repo, "language": lang}]).__enter__()
    except Exception as exc:  # noqa: BLE001
        lab.fallen.append(f"{ws.name}, запуск: {type(exc).__name__}: {exc}")
        return
    with ExitStack() as after:
        after.push(st)
        for step, (name, change) in enumerate([("первая сборка", lambda r: None), *SCENARIOS[kind]]):
            cid = f"incremental.{kind}.{step:02d}"
            try:
                change(repo)
                want = full_dump(binary, repo, ws / "full", lang)
                deadline, delta = time.monotonic() + wait, {"?": 1}
                while time.monotonic() < deadline:
                    if st.alive():
                        raise RuntimeError("база больше не обновится")
                    try:
                        delta = dbdump.diff(dbdump.dump(repo), want)
                    except (sqlite3.Error, FileNotFoundError):
                        delta = {"база": {"only_a": ["не читается"], "only_b": []}}
                    if not delta:
                        break
                    time.sleep(0.25)
                lines = [f"{t}: в работающей базе лишнее {d['only_a'][:2]}, не хватает {d['only_b'][:2]}" for t, d in delta.items()]
                fresh = set(delta) - broken
                lab.add(cid, f"Обновление = пересборка ({kind}): {name}", not delta or (bool(broken) and not fresh and None), area="index", sev="crit",
                        cause=f"incremental-{kind}", table=next(iter(sorted(fresh)), None), lang=kind if kind != "poly" else None,
                        expected="после правки база такая же, как после index --force", actual="; ".join(lines)[:1500], call={"code": f"репозиторий {kind}, шаг: {name}"})
                broken = set(delta)
            except Exception as exc:  # noqa: BLE001
                dead = st.alive()
                lab.add(cid, f"Обновление = пересборка ({kind}): {name}", False, area="index", sev="crit", cause="server-down" if dead else f"incremental-{kind}",
                        expected="сценарий выполняется", actual=f"{type(exc).__name__}: {exc}" + (f"; упал процесс {dead}: {tail(ws / (dead[0] + '.log'), 5)}" if dead else ""))
                if dead:
                    lab.fallen.append(f"{ws.name}, шаг «{name}»: {dead}\n{tail(ws / (dead[0] + '.log'), 12)}")
                    return
                if isinstance(exc, Down):
                    lab.fallen.append(f"{ws.name}, шаг «{name}»: {exc}")
                    return


# ─────────────────────────── аварии ─────────────────────────────────────────

def crashes(lab: Lab, binary: Path, ws: Path) -> None:
    """Файлы с глубокой вложенностью: индексатор обязан их пережить. Отдельный процесс, стенд не страдает."""
    n = 6000
    cases = {"cpp.выражение": ("deep.cpp", "int f(int x) {\n  return " + "(" * n + "x" + ")" * n + ";\n}\n"), "python.список": ("deep.py", "x = " + "[" * n + "]" * n + "\n"),
             "javascript.выражение": ("deep.js", "const x = " + "(" * n + "1" + ")" * n + ";\n"), "bsl.выражение": ("Module.bsl", "Процедура П()\n\tА = " + "(" * n + "1" + ")" * n + ";\nКонецПроцедуры\n"),
             "cpp.типы": ("types.cpp", "struct A{" * 3000 + "};" * 3000), "csharp.типы": ("types.cs", "class A{" * 3000 + "}" * 3000),
             "swift.типы": ("types.swift", "class A{" * 3000 + "}" * 3000), "ruby.типы": ("types.rb", "class A\n" * 3000 + "end\n" * 3000), "php.типы": ("types.php", "<?php " + "function a(){" * 3000 + "}" * 3000)}

    def one(item) -> None:
        key, (name, text) = item
        lang, what = key.split(".")
        root = ws / f"deep_{lang}_{name.split('.')[0]}"
        f.write(root / name, text)
        f.write(root / "ok.py", "def survivor():\n    return 1\n")
        # Демон разбирает файлы в потоках с меньшим стеком, чем команда index, поэтому проверяем именно его.
        st = Stand(binary, ws / f"stand_{root.name}", [{"alias": "deep", "path": root, "language": "python"}])
        st.ws.mkdir(parents=True, exist_ok=True)
        failure = ""
        try:
            st.start(60)
        except Exception as exc:  # noqa: BLE001
            failure = str(exc)
        dead = st.alive()
        log = tail(st.ws / "daemon.log", 3)
        st.stop()
        if not failure and not dead:
            try:
                with Db(root) as c:
                    failure = "" if q(c, "SELECT 1 FROM functions WHERE name = 'survivor'") else "функции survivor из соседнего файла ok.py в индексе нет"
            except (sqlite3.Error, FileNotFoundError) as exc:
                failure = f"база не читается: {exc}"
        lab.add(f"crash.deep.{key}", f"Глубокая вложенность: {lang}, {what}", not failure and not dead, area="index", sev="crit", cause="deep-nesting", lang=lang, table="files",
                call={"code": f"{name}: {what}, вложенность {6000 if what != 'типы' else 3000}. Начало файла: {text[:60]}"},
                crash="daemon" in dead, expected="демон жив, репозиторий готов, соседний файл в индексе", actual=f"упал процесс: {dead}. {log[-400:]}" if dead else failure[-500:])
    with ThreadPoolExecutor(4) as pool:
        list(pool.map(one, cases.items()))
    for folder in ("build", "target", "env"):
        root = ws / "names" / folder / "proj"
        f.write(root / "a.py", "def inside():\n    return 1\n")
        try:
            r = run_cli(binary, ["index", str(root), "--force"], ws / "names_home")
        except Down as exc:
            lab.fallen.append(f"папка {folder}: {exc}")
            continue
        try:
            with Db(root) as c:
                count = q(c, "SELECT COUNT(*) FROM files")[0][0]
        except FileNotFoundError:
            count = 0
        lab.add(f"crash.folder.{folder}", f"Репозиторий внутри папки {folder}", count == 1 or r.returncode != 0, area="index", sev="major", cause="folder-name", table="files",
                call={"code": f"bsl-indexer index …/{folder}/proj --force"}, expected="1 файл в индексе или ошибка", actual=f"код возврата {r.returncode}, файлов в индексе: {count}")
