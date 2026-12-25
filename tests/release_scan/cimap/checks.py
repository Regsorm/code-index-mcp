"""Живые проверки инструментов: действие параметров, неверные значения, форма ответа, сверка между собой."""

from __future__ import annotations

import json
import re
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

from . import fixtures as f
from . import hard as h
from . import whole
from .effects import ACCEPT, BASE, EFFECTS, PY, cut, dig, fpaths, n_lines
from .lab import Answer, Lab

BOGUS = "нет_такого_значения_zz"
GLOB_PARAMS = {"path_glob", "glob", "callee_path_glob"}
# Массовый режим по умолчанию выключен, его параметров в схеме нет — это не «чужие» имена.
SERVICE = {"repo", "repos"}


def run(lab: Lab, ws: Path, workers: int = 8) -> None:
    for tool in BASE:
        lab.add(f"{tool}.present", "Инструмент есть у сервера", lab.has(tool), tool=tool, area="tool", sev="crit", cause="tool-gone",
                expected=f"{tool} в ответе tools/list", actual="инструмента нет. Если он убран намеренно, уберите его из BASE и строк P(…) в cimap/effects.py")
    jobs = [lambda e=e: effect(lab, e) for e in EFFECTS if lab.has(e.tool)]
    jobs += [lambda t=t, p=p, v=v, r=r, why=why: accept(lab, t, p, v, r, why) for t, p, v, r, why in ACCEPT if lab.has(t, p)]
    jobs += [lambda n=n: negative(lab, n) for n in lab.schema]
    jobs += [lambda: polyglot(lab), lambda: formats(lab), lambda: files_match(lab, ws), lambda: grep_truth(lab, ws),
             lambda: cross(lab), lambda: session(lab), lambda: known_traps(lab), lambda: whole.run(lab, ws)]
    with ThreadPoolExecutor(workers) as pool:
        for fut in [pool.submit(guard, lab, j) for j in jobs]:
            fut.result()
    guard(lab, lambda: lint(lab, ws))
    guard(lab, lambda: coverage(lab))


def guard(lab: Lab, job, area: str = "tool") -> None:
    """Сбой самой проверки не должен останавливать прогон: он попадает в отчёт. Если в прошлой версии
    его не было, изменилась форма ответа, и выпуск останавливается. area="source" на выпуск не влияет."""
    try:
        job()
    except Exception as exc:  # noqa: BLE001
        import traceback
        where = traceback.extract_tb(exc.__traceback__)[-1]
        lab.add(f"scanner.crash.{where.name}.{where.lineno}", "Сбой проверки сканера", False, area=area, sev="major",
                cause="scanner-crash", expected="проверка выполняется", actual=f"{type(exc).__name__}: {exc} ({where.filename}:{where.lineno})")


# ─────────────────────────── действие параметров ───────────────────────────

def effect(lab: Lab, e) -> None:
    cid = f"{e.tool}.{e.param}.effect" + (f".{e.tag}" if e.tag else "")
    if not lab.has(e.tool, e.param):
        lab.add(cid, f"Параметр {e.param} есть в схеме", False, tool=e.tool, param=e.param, area="param", sev="crit",
                cause="param-gone", expected=f"параметр {e.param} описан в tools/list", actual="параметра в схеме нет")
        return
    args = {**e.rest, e.param: e.value}
    a = lab.call(e.tool, args, keep=True)
    required = e.param in lab.required(e.tool) or e.param in ("repos", "pattern", "regex", "query", "module", "file_id")
    b = None if required and set(lab.required(e.tool)) - set(e.rest) else lab.call(e.tool, e.rest, keep=True)
    if a.error and not (e.param == "max_response_bytes" or "не найдена" in a.text and not e.tag):
        lab.add(cid, f"Действие параметра {e.param}", False, tool=e.tool, param=e.param, area="answer" if e.sev == "crit" else "param",
                sev="crit", cause="answer-pending" if a.pending else "answer-error", call=a, expected=e.expect, actual=a.short())
        return
    try:
        ok = bool(e.test(a, b))
    except Exception as exc:  # noqa: BLE001 — ответ другой формы
        ok, a.raw["shape"] = False, f"{type(exc).__name__}: {exc}"
    ignored = not ok and b is not None and a.norm() == b.norm()
    lab.add(cid, f"Действие параметра {e.param}", ok, tool=e.tool, param=e.param, area="param" if e.sev != "crit" else "answer",
            sev=e.sev, cause="param-ignored" if ignored else "answer-wrong", call=a, expected=e.expect,
            actual=("ответ такой же, как без параметра: " if ignored else "") + a.short())


def accept(lab: Lab, tool: str, param: str, value: Any, rest: dict, why: str) -> None:
    a = lab.call(tool, {**rest, param: value}, keep=True)
    unknown = param in str(dig(a.data, "unknown_params") or "")
    lab.add(f"{tool}.{param}.accept", f"Параметр {param} принимается", not a.error and not unknown, tool=tool, param=param, area="param",
            sev="major", cause="answer-error", call=a, expected="ответ без ошибки", actual=a.short(), note=f"действие не проверяется: {why}")


# ─────────────────────────── неверные значения ─────────────────────────────

def ptype(spec: dict[str, Any]) -> str:
    t = spec.get("type")
    if isinstance(t, list):
        t = next((x for x in t if x != "null"), None)
    if not t and "anyOf" in spec:
        t = next((x.get("type") for x in spec["anyOf"] if x.get("type") != "null"), None)
    return t or "string"


def strip_unknown(a: Answer) -> str:
    if isinstance(a.data, dict):
        d = {k: v for k, v in a.data.items() if not k.startswith("unknown_param")}
        return Answer(a.tool, a.args, {**a.raw, "data": d}).norm()
    return a.norm()


def negative(lab: Lab, tool: str) -> None:
    base = BASE.get(tool)
    props = lab.params(tool)
    if base is None:
        lab.add(f"{tool}.covered", "Инструмент известен сканеру", None, tool=tool, area="tool", sev="minor", cause="no-coverage",
                expected="есть опорный вызов", actual="новый инструмент: добавьте строку в BASE и EFFECTS (cimap/effects.py)")
        return
    b = lab.call(tool, base, keep=True)
    lab.add(f"{tool}.base", "Опорный вызов отвечает", not b.error, tool=tool, area="tool", sev="crit",
            cause="answer-pending" if b.pending else "answer-error", call=b, expected="содержательный ответ без ошибки", actual=b.short())
    if b.error:
        return
    strict = not dig(lab.schema[tool], "inputSchema", "additionalProperties")

    # лишний параметр: ответ не меняется и сервер говорит, что параметра нет
    if strict:
        extra = {**base, "aaa_probe": BOGUS}
        a = lab.call(tool, extra)
        same = strip_unknown(a) == b.norm()
        told = "aaa_probe" in a.text
        lab.add(f"{tool}.unknown_param", "Лишний параметр не меняет ответ", same or bool(a.error and told), tool=tool, area="param", sev="crit",
                cause="extra-param-hijack", call=a, expected="тот же ответ, что без лишнего параметра, и пометка unknown_params", actual=a.short())
        lab.add(f"{tool}.unknown_param.told", "О лишнем параметре сказано", told, tool=tool, area="param", sev="minor",
                cause="extra-param-silent", call=a, expected="упоминание aaa_probe в unknown_params или в ошибке", actual=a.short())

    # несуществующий репозиторий
    if "repo" in props:
        a = lab.call(tool, {**base, "repo": BOGUS})
        lab.add(f"{tool}.repo.bad", "Неизвестный repo — понятная ошибка", bool(a.error) and not a.pending, tool=tool, param="repo", area="param",
                sev="major", cause="bad-value-silent", call=a, expected="ошибка со списком доступных репозиториев", actual=a.short())

    for name in lab.required(tool):
        a = lab.call(tool, {k: v for k, v in base.items() if k != name})
        lab.add(f"{tool}.{name}.required", f"Без {name} — понятная ошибка", bool(a.error) and name in a.text, tool=tool, param=name, area="param",
                sev="minor", cause="required-unclear", call=a, expected=f"ошибка, где назван параметр {name}", actual=a.short())

    typed = {(e.param): e for e in EFFECTS if e.tool == tool and not e.tag}
    for name, spec in props.items():
        if name in SERVICE:
            continue
        probe_param(lab, tool, name, spec, base, b, typed.get(name))


def probe_param(lab: Lab, tool: str, name: str, spec: dict, base: dict, b: Answer, e) -> None:
    kind = ptype(spec)
    rest = dict(e.rest) if e else dict(base)
    rest.pop(name, None)
    good = e.value if e else None
    if e and (set(lab.required(tool)) - set(rest) - {name}):
        return
    optional = name not in lab.required(tool)
    r0 = lab.call(tool, rest) if optional else None

    # 1. неверный тип
    if kind in ("integer", "boolean") and good is not None:
        wrong: Any = json.dumps(good)
    elif kind == "array" and isinstance(good, list) and good:
        wrong = good[0]
    elif kind == "string":
        wrong = 12345
    else:
        wrong = None
    if wrong is not None and not (kind == "string" and not optional and tool == "bsl_sql"):
        a = lab.call(tool, {**rest, name: wrong})
        right = lab.call(tool, {**rest, name: good}) if good is not None else None
        ok = bool(a.error) or a.warns_about(name) or (right is not None and a.norm() == right.norm() and (r0 is None or a.norm() != r0.norm()))
        if not ok and r0 is not None and right is not None and right.norm() == r0.norm():
            ok = None  # действие параметра на эталоне не видно — судить не по чему
        if not ok and kind == "string" and (r0 is None or a.norm() != r0.norm()):
            ok = True  # число понято как строка
        lab.add(f"{tool}.{name}.type", f"Неверный тип {name}", ok, tool=tool, param=name, area="param", sev="minor", cause="wrong-type-silent",
                call=a, expected=f"ошибка о типе {name} (нужен {kind}) либо то же, что при {json.dumps(good, ensure_ascii=False)}",
                actual="ответ такой же, как без параметра: " + a.short(500))

    # 2. значение вне перечня
    enum = spec.get("enum") or dig(spec, "items", "enum")
    if not enum and (tool, name) in {("get_call_tree", "direction")}:
        enum = ["callers", "callees"]
    if enum:
        val: Any = [BOGUS] if kind == "array" else BOGUS
        a = lab.call(tool, {**rest, name: val})
        ok = bool(a.error) or a.warns_about(BOGUS) or (a.warns_about(str(enum[0])) and a.warns_about(name))
        lab.add(f"{tool}.{name}.enum", f"Неизвестное значение {name}", ok, tool=tool, param=name, area="param", sev="major",
                cause="bad-enum-silent", call=a, expected=f"ошибка или предупреждение: допустимы {', '.join(map(str, enum[:6]))}", actual=a.short())

    # 3. ошибка в маске пути
    if name in GLOB_PARAMS or (tool == "list_files" and name == "pattern"):
        a = lab.call(tool, {**rest, name: "["})
        lab.add(f"{tool}.{name}.badglob", f"Неверная маска в {name}", bool(a.error) or a.warns_about("glob '['", "unclosed", "некорректн"), tool=tool, param=name, area="param",
                sev="major", cause="bad-glob-silent", call=a, expected="ошибка разбора маски: символ [ без пары", actual=a.short())

    # 4. язык: регистр и неизвестное значение
    if name == "language" and e:
        lang = {"poly": "python", "cfg": "bsl"}.get(rest.get("repo"), "python")
        low = lab.call(tool, {**rest, name: lang})
        cap = lab.call(tool, {**rest, name: lang.capitalize()})
        if low.norm() != lab.call(tool, {**rest, name: "java"}).norm():  # фильтр вообще действует
            lab.add(f"{tool}.language.case", "Язык с заглавной буквы", cap.norm() == low.norm() or bool(cap.error) or cap.warns_about(lang.capitalize()),
                    tool=tool, param=name, area="param", sev="minor", cause="language-value", call=cap,
                    expected=f"то же, что при language=\"{lang}\", либо предупреждение", actual=cap.short(400))
            unk = lab.call(tool, {**rest, name: BOGUS})
            lab.add(f"{tool}.language.unknown", "Неизвестный язык", bool(unk.error) or unk.warns_about(BOGUS), tool=tool, param=name, area="param",
                    sev="minor", cause="language-value", call=unk, expected="предупреждение, что такого языка нет", actual=unk.short(400))

    if kind != "integer" or not e:
        return
    # 5. отрицательное число
    a = lab.call(tool, {**rest, name: -5})
    lab.add(f"{tool}.{name}.negative", f"Отрицательное {name}", bool(a.error) or a.warns_about(name, "-5"), tool=tool, param=name, area="param", sev="minor",
            cause="out-of-range-silent", call=a, expected="ошибка или предупреждение о недопустимом значении", actual=a.short(400))
    # 6. ноль для пределов
    if name == "limit":
        a = lab.call(tool, {**rest, name: 0})
        count = n_lines(a) or len(a.rows)
        lies = re.search(r"0 совпадений|нет ни в имени|не найден", a.text)
        lab.add(f"{tool}.limit.zero", "limit=0", bool(a.error) or (not lies and (count == 0 or cut(a))), tool=tool, param=name, area="param", sev="minor",
                cause="limit-zero", call=a, expected="ошибка либо пустой список с пометкой, что результаты есть", actual=a.short(400))
        # 7. усечение видно
        one = lab.call(tool, {**rest, name: 1})
        full = lab.call(tool, rest)
        size = lambda x: n_lines(x) or len(x.rows) or len(fpaths(x) if tool == "list_files" else [])  # noqa: E731
        if size(full) > 1 and not one.error:
            told = cut(one) or bool(re.search(r"обрезан|усеч|увеличьте limit|показан", one.text))
            totals = [v for d in (one.data, one.body) if isinstance(d, dict) for k, v in d.items() if k.endswith("total") and isinstance(v, int)]
            lab.add(f"{tool}.limit.honest", "Обрезка по limit видна в ответе", told or any(t > 1 for t in totals), tool=tool, param=name, area="answer",
                    sev="minor", cause="silent-truncation", call=one, expected="truncated, has_more или total: показана 1 запись из нескольких", actual=one.short(500))
    # 8. значение по умолчанию из описания
    m = re.search(r"(?:default|[Пп]о умолчанию|Default)\s*[:=—-]?\s*(\d+)", spec.get("description") or "")
    if m and "Multi-repo" not in spec["description"] and name == "limit":
        shown = next((d["limit"] for d in (b.body, b.data) if isinstance(d, dict) and isinstance(d.get("limit"), int)), None)
        if shown is not None and "limit" not in base:
            lab.add(f"{tool}.limit.default", "Предел по умолчанию как в описании", shown == int(m.group(1)), tool=tool, param=name, area="param", sev="minor",
                    cause="doc-default", call=b, expected=f"по описанию — {m.group(1)}", actual=f"сервер применил limit={shown}")


# ─────────────────────────── все языки × инструменты ───────────────────────

def polyglot(lab: Lab) -> None:
    for lang, s in f.POLY.items():
        src = s["text"].split("\n")

        def one(tool: str, args: dict, ok_fn, expect: str) -> None:
            if not lab.has(tool):
                return
            a = lab.call(tool, {"repo": "poly", **args}, keep=True)
            try:
                ok = not a.error and bool(ok_fn(a))
            except Exception:  # noqa: BLE001
                ok = False
            lab.add(f"lang.{lang}.{tool}", f"{lang}: {tool}", ok, tool=tool, area="answer", sev="crit",
                    cause="answer-pending" if a.pending else f"lang-{lang}", call=a, expected=expect, actual=a.short(), lang=lang)

        if "alpha" in s:
            al, be, me = s["alpha"], s["beta"], s["method"]
            start = next(i for i, t in enumerate(src, 1) if re.search(rf"\b{al}\b", t) and "return" not in t and "//" not in t and be not in t)
            one("find_symbol", {"name": al}, lambda a: [(x["file_path"], x["line_start"]) for x in a.body["functions"]] == [(s["path"], start)], f"{al} в {s['path']}:{start}")
            one("get_function", {"name": al}, lambda a: a.rows[0]["line_start"] == start and al in a.rows[0]["body"] and be in a.rows[0]["body"], f"тело {al} со строки {start}")
            one("search_function", {"query": al}, lambda a: a.names()[0] == al, f"{al} первой")
            one("get_callees", {"function_name": al}, lambda a: be in a.names("callee"), f"{al} вызывает {be}")
            one("get_callers", {"function_name": al}, lambda a: a.names("caller") == [me], f"{al} вызывается из {me}")
            one("grep_body", {"pattern": be, "path_glob": s["path"]}, lambda a: n_lines(a) >= 2, f"{be} в двух телах")
            one("find_path", {"from": me, "to": be}, lambda a: len(a.rows) == 2, f"{me} → {al} → {be}")
        one("get_class", {"name": s["cls"]}, lambda a: a.names() == [s["cls"]], f"тип {s['cls']}")
        one("get_file_summary", {"path": s["path"]}, lambda a: a.body["file"]["language"] == lang and a.body["file"]["lines_total"] == s["text"].count("\n"), f"язык {lang}, {s['text'].count(chr(10))} строк")
        one("get_imports", {"module": s["import"]}, lambda a: len(a.rows) >= 1, f"импорт {s['import']} находится по имени из кода")


# ─────────────────────────── EDT = Конфигуратор ─────────────────────────────

PAIRS = [("get_object_structure", {"full_name": o["t"] + "." + o["n"]}) for o in f.OBJECTS] + [
    ("get_object_profile", {"full_name": "Document.ЗаказКлиента"}), ("get_data_links", {"object": "Catalog.Номенклатура", "depth": 2}),
    ("find_data_path", {"from": "Document.ЗаказКлиента", "to": "Enum.ВидыЦен"}), ("find_references", {"object": "Catalog.Контрагенты"}),
    ("get_dcs_schema", {"full_name": "Report.АнализПродаж"}), ("get_event_subscriptions", {}), ("get_form_handlers", {"owner_full_name": "Document.ЗаказКлиента"}),
    ("get_register_writers", {"object": "Document.ЗаказКлиента"}), ("get_role_rights", {"role": "Менеджер"}), ("get_role_rights", {"object": "Document.ЗаказКлиента"}),
    ("posting_map", {"object": "Document.ЗаказКлиента"}), ("find_path_bsl", {"from": "ОбработкаПроведения", "to": "ОкруглитьСумму"}),
    ("get_callers", {"function_name": "РассчитатьСумму"}), ("get_callees", {"function_name": "ОбработатьЗаказ"}),
    ("get_call_tree", {"root": "ОбработкаПроведения"}), ("search_terms", {"query": "заказ"}), ("query_call_sites", {"callee": "РассчитатьСумму"}),
    ("get_node_structure", {"name": "ОбработкаПроведения"}), ("bsl_sql", {"sql": "SELECT full_name FROM metadata_objects ORDER BY 1"})]


def canon_paths(text: str) -> str:
    """Свести раскладку файлов двух форматов к общему виду."""
    text = text.replace("src/", "")
    text = re.sub(r"/Ext/Form/Module\.bsl", "/Module.bsl", text)
    text = re.sub(r"/Ext/(\w+\.bsl)", r"/\1", text)
    text = text.replace("/Ext/Template.xml", "/Template").replace("/Template.dcs", "/Template").replace("/Ext/Form.xml", "/Form").replace("/Form.form", "/Form")
    return re.sub(r"(\w+)/(\w+)/\2\.mdo", r"\1/\2.xml", text)


def order_free(o: Any) -> Any:
    if isinstance(o, dict):
        return {k: order_free(v) for k, v in o.items() if k not in ("score", "descriptor_freshness", "id", "content_file")}
    if isinstance(o, list):
        return sorted((order_free(x) for x in o), key=lambda x: json.dumps(x, ensure_ascii=False, sort_keys=True))
    return o


def leaf_diff(a: Any, b: Any, path: str = "", left: str = "выгрузке Конфигуратора", right: str = "EDT") -> list[str]:
    if type(a) is not type(b):
        return [f"{path or 'ответ'}: {json.dumps(a, ensure_ascii=False)[:90]} ≠ {json.dumps(b, ensure_ascii=False)[:90]}"]
    if isinstance(a, dict):
        out = []
        for k in sorted(set(a) | set(b)):
            if k not in a or k not in b:
                have = a.get(k, b.get(k))
                out.append(f"{path}.{k}: есть только в {left if k in a else right} ({json.dumps(have, ensure_ascii=False)[:60]})")
            else:
                out += leaf_diff(a[k], b[k], f"{path}.{k}", left, right)
        return out
    if isinstance(a, list):
        if len(a) != len(b):
            return [f"{path}: {len(a)} ≠ {len(b)} записей"]
        return [x for i, (p, q) in enumerate(zip(a, b)) for x in leaf_diff(p, q, f"{path}[{i}]", left, right)]
    return [] if a == b else [f"{path}: {json.dumps(a, ensure_ascii=False)[:90]} ≠ {json.dumps(b, ensure_ascii=False)[:90]}"]


def formats(lab: Lab) -> None:
    for i, (tool, args) in enumerate(PAIRS):
        if not lab.has(tool):
            continue
        a, b = lab.call(tool, {"repo": "cfg", **args}, keep=True), lab.call(tool, {"repo": "edt", **args}, keep=True)
        da = order_free(json.loads(canon_paths(a.norm()).replace('repo=\'cfg\'', "repo=R"))) if a.kind == "json" else a.text
        db = order_free(json.loads(canon_paths(b.norm()).replace('repo=\'edt\'', "repo=R"))) if b.kind == "json" else b.text
        diff = leaf_diff(da, db)
        what = next((str(v) for k, v in args.items() if k != "depth"), "все")
        num = "" if PAIRS.index((tool, args)) == i and sum(t == tool for t, _ in PAIRS) == 1 else f".{what}"
        lab.add(f"edt.{tool}{num}", f"EDT и Конфигуратор: {tool} ({what})", not diff, tool=tool, area="answer", sev="major", cause="edt-parity",
                call=b, expected="одна и та же конфигурация даёт одинаковый ответ в обоих форматах выгрузки", actual="\n".join(diff[:8]), lang="edt")


# ─────────────────────────── сверка с диском ────────────────────────────────

def files_match(lab: Lab, ws: Path) -> None:
    for repo in ("poly", "cfg", "edt"):
        disk = {p.relative_to(ws / repo).as_posix() for p in (ws / repo).rglob("*") if p.is_file() and ".code-index" not in p.parts}
        a = lab.call("list_files", {"repo": repo, "limit": 500})
        got = set(fpaths(a))
        skipped = {p for p in disk - got if p in (".project",) or p.endswith(".PMF")}
        lab.add(f"files.{repo}.list", f"list_files = диск ({repo})", got == disk - skipped, tool="list_files", area="answer", sev="crit", cause="files-disk", call=a,
                expected=f"{len(disk - skipped)} файлов", actual=f"лишние: {sorted(got - disk)[:5]}; пропущены: {sorted(disk - got - skipped)[:5]}")
        bad_read, bad_stat = [], []
        for rel in sorted(got):
            raw = (ws / repo / rel).read_bytes()
            text = raw.decode("utf-8-sig", "replace")
            r = lab.call("read_file", {"repo": repo, "path": rel})
            have = dig(r.body, "content")
            if have is None or have.lstrip("\ufeff").replace("\r\n", "\n").rstrip("\n") != text.replace("\r\n", "\n").rstrip("\n"):
                bad_read.append(rel)
            s = lab.call("stat_file", {"repo": repo, "path": rel})
            if dig(s.data, "size") != len(raw) or dig(s.data, "lines_total") != len(text.splitlines()):
                bad_stat.append(f"{rel}: size={dig(s.data, 'size')}/{len(raw)}, строк={dig(s.data, 'lines_total')}/{len(text.splitlines())}")
        lab.add(f"files.{repo}.read", f"read_file = содержимое файла ({repo})", not bad_read, tool="read_file", area="answer", sev="crit", cause="files-disk",
                expected="текст файла без изменений", actual=f"расходятся: {bad_read[:5]}")
        lab.add(f"files.{repo}.stat", f"stat_file = размер и число строк ({repo})", not bad_stat, tool="stat_file", area="answer", sev="major", cause="files-disk",
                expected="точный размер и число строк", actual="; ".join(bad_stat[:5]))


GREP_CODE_LANGS = {"py", "js", "ts", "java", "rs", "go", "php", "c", "cpp", "cs", "rb", "swift", "html", "bsl"}


def grep_truth(lab: Lab, ws: Path) -> None:
    cases = [("poly", "regex", r"return \w+\(value\)"), ("poly", "regex", r"^\s*class\s+\w+"), ("poly", "pattern", "hot_target"), ("poly", "regex", r"(?i)LIMIT"),
             ("cfg", "pattern", "СУММУ"), ("cfg", "regex", r"Процедура\s+\w+\("), ("cfg", "regex", "Экспорт$"), ("cfg", "pattern", "&НаКлиенте")]
    for i, (repo, kind, what) in enumerate(cases):
        want = set()
        rx = re.compile(what if kind == "regex" else re.escape(what), re.M | (re.I if kind == "pattern" else 0))
        for p in (ws / repo).rglob("*"):
            if p.is_file() and ".code-index" not in p.parts and p.suffix[1:] in GREP_CODE_LANGS:
                for no, line in enumerate(p.read_text(encoding="utf-8-sig").splitlines(), 1):
                    if rx.search(line):
                        want.add((p.relative_to(ws / repo).as_posix(), no))
        a = lab.call("grep_code", {"repo": repo, kind: what, "limit": 500})
        got = {(p, int(re.match(r"\s*(\d+)", ln).group(1))) for p, ls in a.lines.items() for ln in ls}
        lab.add(f"grep.truth.{i}", f"grep_code = прямой поиск по файлам: {what}", got == want and not a.error, tool="grep_code", param=kind, area="answer", sev="crit",
                cause="grep-truth", call=a, expected=f"{len(want)} строк", actual=f"лишние: {sorted(got - want)[:4]}; пропущены: {sorted(want - got)[:4]}")


# ─────────────────────────── сверка инструментов между собой ────────────────

def cross(lab: Lab) -> None:
    for repo, names in (("cfg", ["РассчитатьСумму", "ОбработатьЗаказ", "СообщитьПользователю", "ОкруглитьСумму"]), ("tricky", ["ОбойтиСтроки", "EnglishFunc", "ТолькоСервер"])):
        bad = []
        for n in names:
            for r in lab.call("get_callers", {"repo": repo, "function_name": n}).rows:
                if "line" not in r or r.get("kind"):
                    continue
                back = lab.call("get_callees", {"repo": repo, "function_name": r["caller"]})
                if not any(x.get("line") == r["line"] and x.get("path") == r["path"] for x in back.rows):
                    bad.append(f"{r['caller']} → {n} ({r['path']}:{r['line']})")
        lab.add(f"cross.callers.{repo}", f"get_callers и get_callees согласованы ({repo})", not bad, tool="get_callees", area="answer", sev="major", cause="cross-tools",
                expected="каждый вызов виден с обеих сторон", actual="; ".join(bad[:5]))
    a, b = lab.call("get_stats", {"repo": "cfg"}), lab.call("bsl_sql", {"repo": "cfg", "sql": "SELECT (SELECT COUNT(*) FROM files), (SELECT COUNT(*) FROM functions), (SELECT COUNT(*) FROM calls)"})
    db = dig(a.data, "db") or {}
    lab.add("cross.stats", "get_stats = счётчики базы", dig(b.rows, 0) == [db.get("total_files"), db.get("total_functions"), db.get("total_calls")], tool="get_stats", area="answer",
            sev="major", cause="cross-tools", call=a, expected=str(dig(b.rows, 0)), actual=str(db))
    a = lab.call("query_call_sites", {"repo": "cfg", "caller": "ОбновитьИтоги"})
    b = lab.call("query_call_sites", {"repo": "cfg", "callee": "РассчитатьСумму"})
    lab.add("query_call_sites.callee.qualified", "Вызов через имя модуля находится по имени процедуры", any(r.get("caller") == "ОбновитьИтоги" for r in b.rows) or b.warns_about("Модуль."),
            tool="query_call_sites", param="callee", area="answer", sev="major", cause="qualified-callee", call=b,
            expected=f"вызов РаботаСЗаказами.РассчитатьСумму из ОбновитьИтоги (get_callers его показывает) или подсказка; по caller он есть: {a.names('callee')}", actual=b.short())


def session(lab: Lab) -> None:
    """Повтор того же вызова в одной сессии: строки вправе не прийти, но ответ обязан это сказать."""
    from .server import McpClient
    c = McpClient(lab.url)
    c.connect()
    args = {"repo": "poly", "pattern": "beta_py"}
    first, second = (Answer("grep_code", args, c.call("grep_code", args)) for _ in range(2))
    ok = not first.error and second.norm() == first.norm() or bool(re.search(r"already|omitted|earlier in this|уже (?:были )?(?:отданы|доставлен|показан)", second.text, re.I))
    lab.add("session.repeat", "Повтор вызова в той же сессии", ok, tool="grep_code", area="answer", sev="major", cause="session-dedup", call=second,
            expected="тот же ответ либо явная пометка, что строки уже были отданы", actual=second.short())


# ─────────────────────────── ловушки из прошлых issue ───────────────────────

def known_traps(lab: Lab) -> None:
    def t(cid: str, title: str, tool: str, args: dict, ok_fn, expect: str, sev: str = "major", area: str = "answer", param: str | None = None, cause: str = "") -> None:
        if not lab.has(tool):
            return
        a = lab.call(tool, args)
        try:
            ok = bool(ok_fn(a))
        except Exception:  # noqa: BLE001
            ok = False
        lab.add(cid, title, ok, tool=tool, param=param, area=area, sev=sev, cause=cause or cid, call=a, expected=expect, actual=a.short())

    is_json = lambda a: a.kind != "text" and not (a.kind == "tool_error" and isinstance(a.data, str) and a.text.lstrip().startswith("{"))  # noqa: E731
    D = "Document.ЗаказКлиента"
    # объект подменяется чужой строкой
    t("posting_map.object.hijack", "Флаг строкой подменяет объект", "posting_map", {"repo": "cfg", "object": D, "include_manager_module": "true"},
      lambda a: a.error and "true" not in str(dig(a.body, "object")) and "include_manager_module" in a.text or dig(a.body, "object") == D, "ответ по Document.ЗаказКлиента или ошибка о типе include_manager_module", "crit", param="object", cause="extra-param-hijack")
    t("get_object_profile.full_name.hijack", "expand строкой подменяет объект", "get_object_profile", {"repo": "cfg", "full_name": D, "expand": "forms.handlers"},
      lambda a: dig(a.body, "full_name") == D or a.error and "expand" in a.text, "паспорт Document.ЗаказКлиента или ошибка о типе expand", "crit", param="full_name", cause="extra-param-hijack")
    # не-1С репозиторий
    chain = [("step_one", "step_two"), ("step_two", "step_three"), ("step_three", "hot_target")]
    calls = lambda a: [(r["caller"], r["callee"]) for r in a.rows]  # noqa: E731
    for tool, args, right in (("find_path", {"from": "step_one", "to": "hot_target"}, lambda a: calls(a) == chain), ("get_call_tree", {"root": "step_one"}, lambda a: calls(a) == chain),
                              ("get_callers", {"function_name": "hot_target"}, lambda a: a.rows and all(y == "hot_target" and re.fullmatch(r"step_three|hot_caller_\d\d", x) for x, y in calls(a)))):
        t(f"extras.poly.{tool}", f"{tool} на репозитории без 1С", tool, {"repo": "poly", **args}, lambda a, right=right: not a.pending and not a.error and right(a),
          "граф вызовов этого репозитория, а не status=indexing: пристройки 1С у этого языка нет", "crit", cause="answer-pending")
    t("extras.poly.get_object_structure", "Инструмент 1С на репозитории без 1С", "get_object_structure", {"repo": "poly", "full_name": D}, lambda a: not a.pending and (a.error or dig(a.body, "found") is False),
      "ошибка «инструмент только для 1С», а не status=indexing навсегда и не объект другого репозитория", cause="answer-pending")
    # тексты ошибок
    t("grep_body.regex.json", "Ошибка в регулярном выражении — корректный JSON", "grep_body", {"repo": "poly", "regex": 'a"('}, is_json, "ответ разбирается как JSON", param="regex", cause="error-not-json")
    t("search_function.query.json", "Пустой запрос — корректный JSON", "search_function", {"repo": "poly", "query": ""}, is_json, "ответ разбирается как JSON", param="query", cause="error-not-json")
    t("search_text.query.json", "Ошибка разбора запроса — корректный JSON", "search_text", {"repo": "poly", "query": '"'}, is_json, "ответ разбирается как JSON", param="query", cause="error-not-json")
    t("search_terms.query.syntax", "Ошибка синтаксиса запроса названа ошибкой", "search_terms", {"repo": "cfg", "query": "(заказ"}, lambda a: a.error or a.warns_about("синтаксис", "syntax"), "ошибка синтаксиса, а не «0 совпадений»", param="query")
    t("query_call_sites.min_depth.256", "min_depth=256", "query_call_sites", {"repo": "tricky", "path": f.TRICKY_PATH, "min_depth": 256}, lambda a: a.error or a.rows == [], "пусто или ошибка: такой глубины нет", param="min_depth")
    t("git_show_file.dir", "Каталог вместо файла", "git_show_file", {"repo": "git", "path": "app"}, lambda a: bool(a.error), "ошибка: это каталог", "minor", param="path")
    t("bsl_sql.float", "Дробное число без потери разрядов", "bsl_sql", {"repo": "cfg", "sql": "SELECT 0.1 + 0.2 AS x, 123456789.123 AS y"}, lambda a: a.rows == [[0.30000000000000004, 123456789.123]], "[[0.30000000000000004, 123456789.123]]", "minor")
    t("get_callers.common_form", "Обработчик общей формы виден в get_callers", "get_callers", {"repo": "tricky", "function_name": "ОткрытьНастройки"}, lambda a: any(r.get("kind") for r in a.rows) and all("ФормаНастроек" in r["path"] for r in a.rows), "привязка к событию формы ФормаНастроек и ничего о других формах")
    t("get_event_subscriptions.event.unknown", "Неизвестное событие", "get_event_subscriptions", {"repo": "cfg", "event": "НетТакогоСобытия"}, lambda a: a.error or a.warns_about("НетТакогоСобытия", "событи"), "подсказка: такого события нет", "minor", param="event", cause="bad-value-silent")
    t("get_object_structure.found.bad", "Неизвестный объект", "get_object_structure", {"repo": "cfg", "full_name": "Document.НетТакого"}, lambda a: a.error or dig(a.body, "found") is False, "ошибка или found=false", param="full_name")
    t("posting_map.object.bad", "Неизвестный документ", "posting_map", {"repo": "cfg", "object": "Document.НетТакого"}, lambda a: a.error or dig(a.body, "object_found") is False or a.warns_about("НетТакого", "не найден"), "ошибка или пометка «не найден»", param="object")
    # пустой диапазон строк
    for tool, word in (("search_function", "alpha_py"), ("search_class", "GammaPy")):
        for param, value in (("language", "java"), ("path_glob", "src/js/**")):
            t(f"{tool}.{param}.hint", f"Подсказка учитывает фильтр {param}", tool, {"repo": "poly", "query": word, param: value}, lambda a: not re.search("этих слов нет", a.text) or a.warns_about("фильтр", "language", "path_glob"),
              f"подсказка, что {word} есть, но отброшен фильтром {param}, или нейтральный текст", cause="hint-false", param=param)
    t("read_file.line_start.beyond", "Строки за концом файла", "read_file", {"repo": "poly", "path": PY, "line_start": 999}, lambda a: a.error or a.warns_about("строк", "lines_total", "line_start"), "ошибка или подсказка: в файле меньше строк", "minor", param="line_start", cause="empty-range-silent")
    t("read_file.line_end.reversed", "Конец диапазона раньше начала", "read_file", {"repo": "poly", "path": PY, "line_start": 9, "line_end": 2}, lambda a: a.error or a.warns_about("line_end", "line_start"), "ошибка, как у git_show_file", "minor", param="line_end", cause="empty-range-silent")
    t("git_log.path.bad", "Несуществующий путь", "git_log", {"repo": "git", "path": "nope.py"}, lambda a: a.error or a.warns_about("nope.py", "путь"), "ошибка, как у git_diff и git_show_file", "minor", param="path", cause="bad-value-silent")
    # кодировка
    t("read_file.cp1251", "Файл в кодировке cp1251", "read_file", {"repo": "hard", "path": h.CP1251_PATH}, lambda a: "Привет" in a.text or a.error or a.warns_about("UTF-8", "кодиров", "encoding"), "текст по-русски или предупреждение о кодировке", "minor", cause="encoding")
    # запись пути
    for form, path in (("dot", "./" + PY), ("slash", "/" + PY), ("back", PY.replace("/", "\\"))):
        t(f"read_file.path.{form}", f"Путь вида {path}", "read_file", {"repo": "poly", "path": path}, lambda a: dig(a.body, "content") == f.POLY["python"]["text"].rstrip("\n") or a.warns_about(PY), "содержимое этого файла или подсказка с верным путём", "minor", param="path", cause="path-spelling")
    t("grep_code.path_glob.dot", "Маска с ./ в начале", "grep_code", {"repo": "poly", "pattern": "beta_py", "path_glob": "./src/**"}, lambda a: n_lines(a) == 2 or a.warns_about("./"), "2 строки или подсказка", "minor", param="path_glob", cause="path-spelling")


# ─────────────────────────── форма всех ответов ─────────────────────────────

PATH_KEYS = ("path", "file_path", "file", "source_path", "content_file", "code_path")
EMPTY_PATH_OK = ("get_stats", "health")


def lint(lab: Lab, ws: Path) -> None:
    """Просмотреть каждый полученный ответ: JSON, пути, номера строк, счётчики."""
    sizes: dict[tuple[str, str], int | None] = {}

    def file_lines(repo: str, rel: str) -> int | None:
        if (repo, rel) not in sizes:
            p = ws / repo / rel
            sizes[(repo, rel)] = len(p.read_bytes().decode("utf-8", "replace").splitlines()) if p.is_file() else None
        return sizes[(repo, rel)]

    found: dict[str, dict[str, list[tuple[Answer, str]]]] = {t: {} for t in lab.schema}
    seen: dict[str, int] = {t: 0 for t in lab.schema}
    for a in list(lab.calls.values()):
        if a.tool not in found:
            continue
        seen[a.tool] += 1
        bad = found[a.tool]
        if a.kind == "transport":
            bad.setdefault("transport", []).append((a, a.text))
            continue
        if a.kind == "text" and a.text.lstrip()[:1] in "{[" and a.text.strip():
            bad.setdefault("json", []).append((a, a.text[:300]))
        if a.error or a.kind != "json":
            continue
        repo = a.args.get("repo")

        def walk(o: Any, trail: str) -> None:
            if isinstance(o, dict):
                for k in PATH_KEYS:
                    v = o.get(k)
                    if isinstance(v, str) and repo in ("poly", "cfg", "edt", "tricky", "hard") and a.tool not in EMPTY_PATH_OK:
                        n = file_lines(repo, v) if v else None
                        if n is None and k in ("path", "file_path", "source_path", "content_file", "code_path"):
                            bad.setdefault("path", []).append((a, f"{trail}.{k} = {json.dumps(v, ensure_ascii=False)}: такого файла нет"))
                        for ln in ("line", "line_start", "line_end"):
                            if n and o.get(ln) == 0:
                                bad.setdefault("line0", []).append((a, f"{trail}: {v}, {ln}=0"))
                            elif n and isinstance(o.get(ln), int) and not 1 <= o[ln] <= n:
                                bad.setdefault("line", []).append((a, f"{trail}: {v}, {ln}={o[ln]}, в файле {n} строк"))
                for k, v in o.items():
                    if isinstance(v, list) and isinstance(o.get(k + "_shown"), int) and o[k + "_shown"] != len(v):
                        bad.setdefault("counts", []).append((a, f"{trail}.{k}: {len(v)} записей, {k}_shown={o[k + '_shown']}"))
                    if isinstance(v, list) and isinstance(o.get(k + "_total"), int) and o[k + "_total"] < len(v):
                        bad.setdefault("counts", []).append((a, f"{trail}.{k}: {len(v)} записей больше {k}_total={o[k + '_total']}"))
                    walk(v, f"{trail}.{k}")
            elif isinstance(o, list):
                for i, v in enumerate(o):
                    walk(v, f"{trail}[{i}]")
        walk(a.data, "")
    titles = {"transport": ("Сервер отвечает на каждый вызов", "ответ MCP", "crit", "no-reply"), "json": ("Ответ — корректный JSON", "JSON без ошибок разбора", "major", "error-not-json"),
              "path": ("Пути в ответах существуют", "каждый путь указывает на файл репозитория", "major", "answer-path"),
              "line": ("Номера строк в пределах файла", "строки в пределах файла", "major", "answer-line"),
              "line0": ("Нет строк с номером 0", "номер строки от 1 или поля нет вовсе, как в get_callers", "minor", "line-zero"),
              "counts": ("Счётчики совпадают со списками", "X_shown равен длине списка X", "major", "answer-counts")}
    for tool, bad in found.items():
        for kind, (title, expect, sev, cause) in titles.items():
            hits = bad.get(kind, [])
            uniq = list(dict.fromkeys(re.sub(r"\[\d+\]", "[]", m) for _a, m in hits))
            lab.add(f"{tool}.form.{kind}", title, not hits if seen[tool] else None, tool=tool, area="answer", sev=sev, cause=cause, call=hits[0][0] if hits else None,
                    expected=expect, actual=f"в {len(hits)} ответах из {seen[tool]}: " + "; ".join(uniq[:4]))


def coverage(lab: Lab) -> None:
    """Параметры, действие которых сканер ещё не умеет проверять."""
    done = {(c["tool"], c["param"]) for c in lab.checks if c.get("param") and c["id"].split(".")[2:3] in (["effect"], ["accept"])}
    for tool in lab.schema:
        for p in lab.params(tool):
            if p != "repo" and (tool, p) not in done:
                lab.add(f"{tool}.{p}.coverage", f"Проверка действия {p}", None, tool=tool, param=p, area="param", sev="minor", cause="no-coverage",
                        expected="строка в EFFECTS (cimap/effects.py)", actual="новый параметр: сканер его пока не проверяет")
    # В описании названы параметры, которых нет в схеме
    allp = {p for t in lab.schema for p in lab.params(t)} | {"names", "full_names", "paths"}
    for tool, t in lab.schema.items():
        texts = [("описание инструмента", t.get("description") or "")] + [(f"описание {k}", v.get("description") or "") for k, v in lab.params(tool).items()]
        ghosts = []
        for where, text in texts:
            for w in re.findall(r"['`‘«]([a-z]+(?:_[a-z]+)*)['`’»]", text):
                if w in ("names", "full_names", "paths") and w not in lab.params(tool) and w in allp:
                    ghosts.append(f"{where}: '{w}'")
        lab.add(f"{tool}.doc.params", "Описание называет только существующие параметры", not ghosts, tool=tool, area="tool", sev="minor", cause="doc-ghost-param",
                expected="все параметры из описания есть в схеме", actual="; ".join(ghosts))
