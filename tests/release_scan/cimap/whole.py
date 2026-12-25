"""Ответы целиком: каждая строка списка и каждое поле, названное в эталоне, сверяются с ним. Проверка по числу строк
или по одному полю не замечает ни чужой строки, ни повторённой, ни неверного номера строки. Поле, которого в эталоне нет,
ошибкой не считается: ответ могли дополнить."""

from __future__ import annotations

from collections import Counter
from pathlib import Path
from typing import Any, Callable

from . import fixtures as f
from .effects import BASE, D, M, PY, REG, TR
from .lab import Lab
from .truth import EVENTS, NO, Call, Code, git, gaps, link_path, links, links_around, python, type_name

ORDER = "Documents/ЗаказКлиента/Ext/ObjectModule.bsl"
MANAGER = "Documents/ЗаказКлиента/Ext/ManagerModule.bsl"
FORM = "Documents/ЗаказКлиента/Forms/ФормаДокумента/Ext/Form/Module.bsl"
COMMON = "CommonModules/ОбщегоНазначения/Ext/Module.bsl"
PARTNER = "Catalog.Контрагенты"
CFG, POLY, TRICKY = {"repo": "cfg"}, {"repo": "poly"}, {"repo": "tricky"}


def at(text: str, what: str) -> int:
    """Номер строки, где это написано."""
    return next(i for i, x in enumerate(text.split("\n"), 1) if what in x)


def found(text: str, what: str) -> list[str]:
    """Строки файла в записи grep_code: «номер: текст»."""
    return [f"{i}: {x}" for i, x in enumerate(text.rstrip("\n").split("\n"), 1) if what in x]


def expected(ws: Path) -> list[tuple[str, str, dict[str, Any], Callable[[], Any]]]:
    """(метка, инструмент, аргументы, эталон ответа)."""
    cfg, tricky = Code(f.bsl_cfg_files()), Code(f.tricky_files())
    text = f.POLY["python"]["text"]
    funcs, classes = python(text)
    poly = f.poly_files()
    size = {p: len(t.encode()) for p, t in poly.items()}
    langs = {spec["path"]: name for name, spec in f.POLY.items()}
    objects = {f"{o['t']}.{o['n']}": o for o in f.OBJECTS}
    names = sorted([*objects, *(f"CommonModule.{m}" for m in f.MODULES), *(f"EventSubscription.{s[0]}" for s in f.SUBSCRIPTIONS), *(f"Role.{r}" for r in f.ROLES),
                    "Report.АнализПродаж.Template.ОсновнаяСхемаКомпоновкиДанных"])

    def ends(a: str, b: str) -> dict[str, Any]:
        return {"found": True, "from": a, "from_found": True, "to": b, "to_found": True}

    def row(c: Call, name: str = "") -> dict[str, Any]:
        """Строка вызова; путь к вызываемой процедуре - только когда она в другом модуле."""
        return {"caller": c.caller, "callee": name or c.callee, "line": c.line, "path": c.path,
                "callee_path": c.target.path if c.target and c.target.path != c.path else NO}

    def key(path: str, name: str) -> str:
        return f"{path}::{name}"

    def chain(a: str, b: str) -> dict[str, Any]:
        return {**ends(a, b), "path": tuple(row(c) for c in cfg.chain(a, b))}

    def chain_bsl(a: str, b: str) -> dict[str, Any]:
        return {**ends(a, b), "path": tuple({"call_type": "direct", "callee": c.callee, "callee_key": key(c.target.path, c.target.name),
                                             "caller": key(c.path, c.caller)} for c in cfg.chain(a, b))}

    def tree() -> dict[str, Any]:
        rows = cfg.below("ОбработкаПроведения", 3)

        def node(name: str, depth: int) -> list[dict[str, Any]]:
            return [{"name": c.name, "line": c.line, "children": node(c.name, depth + 1)} for d, c in rows if d == depth and c.caller == name]
        return {"root": "ОбработкаПроведения", "direction": "callees", "edge_count": len(rows),
                "edges": [{**row(c, c.name), "depth": d} for d, c in rows], "tree": {"name": "ОбработкаПроведения", "children": node("ОбработкаПроведения", 1)}}

    def callees(name: str) -> list[dict[str, Any]]:
        return [{"caller": c.caller, "callee": c.callee, "line": c.line, "path": c.path, "callee_path": c.target.path, "callee_line": c.target.start}
                for c in cfg.calls if c.caller == name and c.target]

    def callers(name: str) -> list[dict[str, Any]]:
        return [{"caller": c.caller, "callee": c.callee, "line": c.line, "path": c.path} for c in cfg.calls if c.target and c.target.name == name]

    def link(x: tuple[str, str, str, str]) -> dict[str, Any]:
        return {"link_kind": x[0], "from_object": x[1], "from_path": x[2], "to_object": x[3]}

    def side(name: str, obj: str, depth: int = 1) -> dict[str, Any]:
        rows = links_around(obj, name == "in", depth)
        return {name: [{**link(x), "depth": d, "is_composite": False, "is_universal": False} for d, x in rows],
                f"{name}_total": len(rows), f"{name}_shown": len(rows), f"{name}_truncated": False, f"{name}_has_more": False,
                f"{name}_by_kind": dict(Counter(x[0] for _, x in rows))}

    def references() -> dict[str, Any]:
        refs = [link(x) for x in links() if x[3] == PARTNER]
        rights = [{"role_name": r, "right_name": n} for r, objs in f.ROLES.items() for n, on in objs.get(PARTNER, {}).items() if on]
        return {"found": True, "object": PARTNER,
                "data_refs": {"total": len(refs), "by_link_kind": dict(Counter(x["link_kind"] for x in refs)),
                              "sample": [{k: v for k, v in x.items() if k != "to_object"} for x in refs]},
                "code_usages": {"total": 1, "by_usage_kind": {"query": 1},
                                "sample": [{"file_path": COMMON, "line": at(f.M_COMMON, "Справочник.Контрагенты"), "usage_kind": "query"}]},
                "role_rights": {"total": len(rights), "roles": len({x["role_name"] for x in rights}), "sample": rights}}

    def rights(role: str) -> dict[str, Any]:
        def rows(on: bool) -> list[dict[str, Any]]:
            return [{"object": o, "rights": r} for o, rs in f.ROLES[role].items() if (r := [n for n, v in rs.items() if v is on])]
        return {"role": role, "role_found": True, "objects": rows(True), "objects_count": len(rows(True)), "role_explicit_denials": rows(False),
                "set_for_new_objects": False, "set_for_attributes_by_default": False, "independent_rights_of_child_objects": False}

    def rights_on(obj: str) -> dict[str, Any]:
        def rows(on: bool) -> list[dict[str, Any]]:
            return [{"role": r, "rights": n} for r, objs in f.ROLES.items() if (n := [k for k, v in objs.get(obj, {}).items() if v is on])]
        return {"object": obj, "object_found": True, "roles": rows(True), "roles_count": len(rows(True)), "explicit_denials": rows(False)}

    def fields(o: dict[str, Any], part: str) -> list[dict[str, Any]]:
        return [{"name": n, "type": type_name(t)} for n, t in o.get(part, [])]

    def parts(o: dict[str, Any]) -> dict[str, Any]:
        return {"attributes": fields(o, "attrs"), "dimensions": fields(o, "dims"), "resources": fields(o, "res"),
                "tabular_sections": [{"name": n, "attributes": [{"name": a, "type": type_name(t)} for a, t in rows]} for n, rows in o.get("tabs", [])]}

    def structure(name: str) -> dict[str, Any]:
        o = objects[name]
        tabs = [{**t, "synonym": t["name"]} for t in parts(o)["tabular_sections"]]  # так их подписывает fixtures
        return {"full_name": name, "meta_type": o["t"], "name": o["n"], "synonym": o["s"],
                "attributes": {**parts(o), "tabular_sections": tabs, **({"posting": {"Posting": "Allow"}} if o["t"] == "Document" else {})},
                "counts": {k: len(v) for k, v in parts(o).items()}}

    def forms() -> dict[str, Any]:
        rows = [{"event": EVENTS[e], "handler": h, "element": el or NO} for e, h, el in f.FORM_EVENTS]
        return {"forms": [{"form_name": "ФормаДокумента", "handlers": rows}], "forms_total": 1}

    def profile() -> dict[str, Any]:
        out = [x for x in links() if x[1] == D and x[0] != "recorder"]
        return {**{k: v for k, v in structure(D).items() if k not in ("attributes", "counts")}, "found": True, "structure": parts(objects[D]), **forms(),
                "forms_handlers_total": len(f.FORM_EVENTS), "modules_total": 3,
                "modules": [{"code_path": p, "module_type": t, "extension_name": ""} for p, t in ((FORM, "FormModule"), (MANAGER, "ManagerModule"), (ORDER, "ObjectModule"))],
                "data_links": {"out_total": len(out), "out_by_kind": dict(Counter(x[0] for x in out)), "writes_to_registers": [REG], "written_by_documents": [],
                               "incoming_refs_count": sum(x[3] == D for x in links()),
                               "usage_channels": {"code_total": 1, "code_by_kind": {"query": 1}, "platform_entry_points": {"form_event": len(f.FORM_EVENTS)}}}}

    def subscriptions() -> dict[str, Any]:
        rows = [{"name": n, "event": EVENTS[e], "sources": ["cfg:" + src], "handler_module": "CommonModule." + h.split(".")[0],
                 "handler_proc": h.split(".")[1], "source_path": f"EventSubscriptions/{n}.xml", "owner": "", "type_sets": []} for n, src, e, h in f.SUBSCRIPTIONS]
        return {"subscriptions": rows, "count": len(rows), "total": len(rows), "truncated": False, "complete": True, "warnings": [],
                "subscriptions_total": len(rows), "subscriptions_shown": len(rows), "subscriptions_has_more": False}

    def posting() -> dict[str, Any]:
        seen = ["ОбработкаПроведения", *(c.name for _, c in cfg.below("ОбработкаПроведения", 3) if c.target)]
        files = sorted({cfg.proc(n).path for n in seen})
        return {"object": D, "entry_point": key(ORDER, "ОбработкаПроведения"), "declared": {"count": 1, "registers": [REG], "truncated": False},
                "path": {"files": files, "files_count": len(files), "procedures": seen, "procedures_count": len(seen)},
                "registers_without_code": [], "mentions": {"count": 0, "rows": []},
                "writes": {"count": 1, "total": 1, "complete": True, "truncated": False, "has_more": False, "rows": [
                    {"register": REG, "file": ORDER, "procedure": "ОбработкаПроведения", "line": at(f.M_ORDER_OBJECT, "Добавить("), "member": "Добавить", "hits": 1, "level": "register"}]}}

    def schema() -> dict[str, Any]:
        query = f.DCS.split("<query>")[1].split("</query>")[0]
        return {"schemas_count": 1, "schemas": [{
            "owner": "Report.АнализПродаж", "template_full_name": "Report.АнализПродаж.Template.ОсновнаяСхемаКомпоновкиДанных", "reads": [D],
            "data_sets_count": 1, "data_sets": [{"name": "НаборПродажи", "kind": "query", "data_source": "ИсточникДанных1", "query": query,
                                                "fields": [{"name": "Контрагент"}, {"name": "Количество"}]}],
            "fields_count": 2, "calculated_fields": [], "calculated_fields_count": 0, "links": [], "links_count": 0, "variants": [], "variants_count": 0, "totals": [{"name": "Количество", "expression": "Сумма(Количество)"}],
            "totals_count": 1, "parameters": [{"name": "Период", "value_type": "Дата", "available_as_field": True}], "parameters_count": 1}]}

    def sites() -> list[dict[str, Any]]:
        return [{"caller": c.caller, "callee": c.callee, "line": c.line, "path": TR, "depth": len(c.stack), "in_loop": "loop" in c.stack, "in_exception": "try" in c.stack}
                for c in tricky.calls if c.path == TR]

    def node() -> dict[str, Any]:
        p = tricky.proc("ОбойтиСтроки")
        blocks = [{"kind": k, "line_start": a, "line_end": b, "depth": d} for k, a, b, d in tricky.blocks[p.name]]
        return {"procedure": p.name, "path": TR, "line_start": p.start, "line_end": p.end, "lines": p.end - p.start + 1, "blocks": blocks, "blocks_count": len(blocks),
                "max_depth": 1 + max(x["depth"] for x in blocks), "calls_count": sum(c.caller == p.name for c in tricky.calls),
                "variables": [{"name": "Итог", "line": at(f.M_TRICKY, "Перем Итог")}], "variables_count": 1, "module_variables": []}

    def line_context(source: Code, path: str, line: int) -> dict[str, Any]:
        p = next(p for p in source.procs if p.path == path and p.start <= line <= p.end)
        blocks = [{"kind": k, "line_start": a, "line_end": b} for k, a, b, _ in source.blocks[p.name] if a <= line <= b]
        kinds = {x["kind"] for x in blocks}
        return {"path": path, "line": line, "line_found": True, "procedure": {"name": p.name, "line_start": p.start, "line_end": p.end}, "blocks": blocks,
                "depth": len(blocks), "in_loop": "loop" in kinds, "in_exception": "try" in kinds}

    def pick(o: dict[str, Any], *skip: str, **more: Any) -> dict[str, Any]:
        return {**{k: v for k, v in o.items() if k not in skip}, **more}

    def func(name: str) -> dict[str, Any]:
        return next(x for x in funcs if x["name"] == name)

    def twins() -> list[dict[str, Any]]:
        return [pick(python(poly[p])[0][0], "body", "is_async", file_path=p) for p in ("src/graph/dup_left.py", "src/graph/dup_right.py")]

    def summary() -> dict[str, Any]:
        return {"file": {"path": PY, "language": "python", "file_size": size[PY], "lines_total": text.count("\n")},
                "functions": [pick(x, "body") for x in funcs], "functions_total": len(funcs), "classes": [pick(x, "body") for x in classes], "classes_total": len(classes),
                "imports": [{"kind": "import", "line": 1, "module": "json", "name": None, "alias": None}, {"kind": "from", "line": 2, "module": "os", "name": "path", "alias": "ospath"}],
                "variables": [{"name": "LIMIT_PY", "value": "10", "line": at(text, "LIMIT_PY")}]}

    def listing() -> list[str]:
        lang = {**{p: "text" for p in f.POLY_TEXT}, **{p: "python" for p in f.POLY_GRAPH}, **langs}
        return [f"{p} | {lang[p]} | {t.count(chr(10))} lines | {size[p]}" for p, t in poly.items()]

    repo = ws / "git"

    def commit(rev: str) -> dict[str, Any]:
        h, d, s = git(repo, "log", "-1", "--format=%H%n%cd%n%s", "--date=format:%Y-%m-%dT%H:%M:%SZ", rev).splitlines()
        return {"hash": h, "date": d, "subject": s}

    def history() -> dict[str, Any]:
        rows = tuple({**commit(h), "short": h[:7], "author": "Scanner"} for h in git(repo, "log", "--format=%H").split())
        return {"commits": rows, "total": len(rows), "shown": len(rows), "truncated": False}

    def changed() -> dict[str, Any]:
        status = {p: s for s, p in (x.split("\t") for x in git(repo, "diff", "--name-status", "HEAD~3", "HEAD").splitlines())}
        rows = [{"path": p, "status": status[p], "insertions": int(a), "deletions": int(b), "binary": False}
                for a, b, p in (x.split("\t") for x in git(repo, "diff", "--numstat", "HEAD~3", "HEAD").splitlines())]
        return {"files": rows, "files_changed": len(rows), "insertions": sum(x["insertions"] for x in rows), "deletions": sum(x["deletions"] for x in rows),
                "from": commit("HEAD~3"), "to": commit("HEAD"), "truncated": False}

    def changed_functions() -> dict[str, Any]:
        return {"functions": [{"name": "first", "path": "app/main.py", "change": "modified", "line_start": 1, "line_end": 2, "old_line_start": 1, "old_line_end": 2, "changed_lines": 2},
                              {"name": "second", "path": "app/main.py", "change": "added", "line_start": 5, "line_end": 6, "changed_lines": 2},
                              {"name": "helper", "path": "app/util.py", "change": "added", "line_start": 1, "line_end": 2, "changed_lines": 2}],
                "functions_total": 3, "by_change": {"added": 2, "modified": 1}, "changes_outside_functions": [],
                "files_skipped": [{"path": "README.md"}], "files_total": 3, "files_examined": 3, "files_truncated": False, "from": commit("HEAD~3"), "to": commit("HEAD")}

    return [(tag, tool, args or BASE[tool], want) for tag, tool, args, want in [
        ("", "bsl_sql", None, lambda: {"columns": ("full_name",), "row_count": len(names), "truncated": False, "rows": tuple((n,) for n in names)}),
        ("", "find_data_path", None, lambda: {**ends(D, "Catalog.Договоры"), "path": tuple(link(x) for x in link_path(D, "Catalog.Договоры"))}),
        (".enum", "find_data_path", {**CFG, "from": D, "to": "Enum.ВидыЦен"}, lambda: {**ends(D, "Enum.ВидыЦен"), "path": tuple(link(x) for x in link_path(D, "Enum.ВидыЦен"))}),
        ("", "find_path", None, lambda: chain("ОбработкаПроведения", "ОкруглитьСумму")),
        (".other", "find_path", {**CFG, "from": "ОбработкаПроведения", "to": "СообщитьПользователю"}, lambda: chain("ОбработкаПроведения", "СообщитьПользователю")),
        ("", "find_path_bsl", None, lambda: chain_bsl("ОбработкаПроведения", "ОкруглитьСумму")),
        (".other", "find_path_bsl", {**CFG, "from": "ОбработкаПроведения", "to": "СообщитьПользователю"}, lambda: chain_bsl("ОбработкаПроведения", "СообщитьПользователю")),
        ("", "find_references", None, references),
        ("", "get_call_tree", None, tree), ("", "get_callees", None, lambda: callees("ОбработатьЗаказ")), ("", "get_callers", None, lambda: callers("РассчитатьСумму")),
        ("", "get_data_links", None, lambda: {"object": PARTNER, "found": True, **side("in", PARTNER), **side("out", PARTNER)}),
        (".deep", "get_data_links", {**CFG, "object": "Catalog.Договоры", "direction": "in", "depth": 2},
         lambda: {"object": "Catalog.Договоры", "found": True, "depth": 2, "direction": "in", **side("in", "Catalog.Договоры", 2)}),
        (".document", "get_data_links", {**CFG, "object": D}, lambda: {"object": D, "found": True, **side("in", D), **side("out", D)}),
        ("", "get_dcs_schema", None, schema), ("", "get_event_subscriptions", None, subscriptions), ("", "get_form_handlers", None, forms),
        ("", "get_object_profile", None, profile), ("", "get_object_structure", None, lambda: structure(D)),
        (".register", "get_object_structure", {**CFG, "full_name": REG}, lambda: structure(REG)),
        ("", "get_register_writers", None, lambda: {"object": D, "found": True, "writes_to": [REG], "writes_to_count": 1, "writes_to_truncated": False, "writers": [], "writers_count": 0, "writers_truncated": False}),
        (".register", "get_register_writers", {**CFG, "object": REG}, lambda: {"object": REG, "found": True, "writers": [D], "writers_count": 1, "writers_truncated": False, "writes_to": [], "writes_to_count": 0, "writes_to_truncated": False}),
        ("", "get_role_rights", None, lambda: rights("Менеджер")), (".object", "get_role_rights", {**CFG, "object": D}, lambda: rights_on(D)),
        ("", "posting_map", None, posting), ("", "query_call_sites", None, lambda: {"calls": sites(), "count": len(sites())}), ("", "get_node_structure", None, node),
        ("", "get_line_context", None, lambda: line_context(cfg, M, 13)), (".nested", "get_line_context", {**TRICKY, "path": TR, "line": 12}, lambda: line_context(tricky, TR, 12)),
        ("", "search_terms", None, lambda: {"results": [{"proc_key": key(p.path, p.name)} for p in cfg.procs if "заказ" in key(p.path, p.name).lower()]}),
        ("", "get_function", None, lambda: [pick(func("alpha_py"), path=PY)]), ("", "get_class", None, lambda: [pick(classes[1], path=PY)]),
        ("", "get_file_summary", None, summary), ("", "search_class", None, lambda: [pick(classes[1], "body", file_path=PY)]),
        (".twins", "search_function", {**POLY, "query": "same_name"}, twins), (".twins", "find_symbol", {**POLY, "name": "same_name"}, lambda: {"functions": twins(), "classes": [], "variables": [], "imports": []}),
        ("", "find_symbol", None, lambda: {"functions": [pick(func("alpha_py"), "body", "is_async", file_path=PY)], "classes": [], "variables": [], "imports": []}),
        (".alias", "get_imports", {**POLY, "module": "os"}, lambda: [{"kind": "from", "line": 2, "module": "os", "name": "path", "alias": "ospath"}]),
        ("", "stat_file", None, lambda: {"path": PY, "exists": True, "category": "code", "language": "python", "size": size[PY], "lines_total": text.count("\n"), "oversize": False}),
        ("", "read_file", None, lambda: {"category": "code", "content": text.rstrip("\n"), "lines_total": text.count("\n"), "lines_returned": text.count("\n"), "file_size": size[PY], "truncated": False}),
        ("", "list_files", None, listing),
        (".lines", "grep_code", {**POLY, "pattern": "beta_py"}, lambda: {"files": {PY: tuple(found(text, "beta_py"))}}),
        (".lines", "grep_body", {**POLY, "pattern": "step_three"}, lambda: {"files": {"src/graph/chain_a.py": ("step_two (function) L5-6: 6", "step_three (function) L9-10: 9")}}),
        ("", "grep_text", None, lambda: {"files": {p: tuple(found(poly[p], "poly_")) for p in ("docs/config.json", "docs/settings.yaml")}}),
        ("", "search_text", None, lambda: [{"path": "docs/guide.md"}]),
        ("", "git_log", None, history), ("", "git_changed_files", None, changed), ("", "git_changed_functions", None, changed_functions),
        ("", "git_changes_by_object", None, lambda: {"objects": [{"object_name": "CommonModules.РаботаСЗаказами", "meta_type": "CommonModule", "files_changed": 1, "insertions": 1, "deletions": 1}],
                                                     "objects_total": 1, "ungrouped": {"files_changed": 0}, "totals": {"files_changed": 1, "insertions": 1, "deletions": 1, "objects_total": 1}}),
        ("", "git_diff", None, lambda: {"path": "app/util.py", "status": "M", "insertions": 1, "deletions": 1, "binary": False, "patch": git(repo, "diff", "HEAD~1", "HEAD", "--", "app/util.py"),
                                        "from": commit("HEAD~1"), "to": commit("HEAD")}),
        ("", "git_show_file", None, lambda: {"path": "app/util.py", "content": "def helper():\n    return 5", "line_start": 1, "line_end": 2, "lines_total": 2, "lines_returned": 2, "rev": commit("HEAD"), "truncated": False}),
    ]]


SILENT = 10  # короче этого программа список без признака не обрезает: наименьший такой предел у definitions_total и namesakes_total


def nested(sets: list[Any]) -> int:
    return sum(1 + nested(x.get("items") or [] if isinstance(x, dict) else []) for x in sets)


def miscounted(o: Any, at: str = "") -> list[str]:
    """Счётчик рядом со списком (items и items_total, items_count, items_shown), который ему противоречит.
    data_sets_count считает и части объединений, они лежат в items своего набора."""
    if isinstance(o, list):
        return [x for i, v in enumerate(o) for x in miscounted(v, f"{at}[{i}]")]
    if not isinstance(o, dict):
        return []
    out = [x for k, v in o.items() for x in miscounted(v, f"{at}.{k}")]
    for k, v in o.items():
        name, _, kind = k.rpartition("_")
        if kind not in ("total", "count", "shown") or not isinstance(v, int) or not isinstance(o.get(name), (list, dict)):
            continue
        n = nested(o[name]) if name == "data_sets" else len(o[name])
        if kind == "shown":
            wrong = v != n
        else:
            more, end = o.get(f"{name}_has_more"), (o.get(f"{name}_offset") or 0) + n
            cut = more or o.get("truncated") or o.get(f"{name}_truncated") or o.get(f"{name}_listed") is False or o.get(f"{name}_shown", v) < v
            wrong = n > 0 and v < end or v > end and not cut and n < SILENT or kind == "total" and more is True and v <= end
        if wrong:
            out.append(f"{at}.{k} = {v}, а в {name} записей {n}")
    return out


def counts(lab: Lab) -> None:
    """Счётчики всех ответов прогона: в эталон они входят не у каждого вызова."""
    for tool in lab.schema:
        bad = [(a, x) for a in list(lab.calls.values()) if a.tool == tool and a.kind == "json" for x in miscounted(a.data)]
        lab.add(f"{tool}.counts", "Счётчики сходятся со списками", not bad, tool=tool, area="answer", sev="major", cause="answer-wrong", call=bad[0][0] if bad else None,
                expected="число записей в списке или больше, если ответ говорит, что показано не всё", actual="; ".join(x for _, x in bad[:6]))


def run(lab: Lab, ws: Path) -> None:
    for tag, tool, args, want in expected(ws):
        if not lab.has(tool):
            continue
        a = lab.call(tool, args)
        diff = [a.short()] if a.error else gaps(a.body, want())
        lab.add(f"{tool}.whole{tag}", "Ответ целиком", not diff, tool=tool, area="answer", sev="crit",
                cause="answer-pending" if a.pending else "answer-error" if a.error else "answer-wrong", call=a, expected="все строки и поля как в эталоне, лишних строк нет", actual="; ".join(diff[:6]))
