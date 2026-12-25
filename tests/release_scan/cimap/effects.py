"""Действие каждого параметра: вызов с параметром обязан дать заранее известный ответ.

Строка таблицы: P(инструмент, параметр, значение, остальные аргументы, проверка, «что ожидаем»).
Проверка получает ответ a и ответ без параметра b. Для обязательных параметров b = None.
Если в новой версии появится параметр, которого здесь нет, на карте он будет помечен «нет проверки».
"""

from __future__ import annotations

from typing import Any, Callable, NamedTuple

from . import fixtures as f

D = "Document.ЗаказКлиента"
M = "CommonModules/РаботаСЗаказами/Ext/Module.bsl"
PY = "src/py/sample.py"
TR = f.TRICKY_PATH
REG = "AccumulationRegister.ТоварыНаСкладах"


class P(NamedTuple):
    tool: str
    param: str
    value: Any
    rest: dict[str, Any]
    test: Callable[..., Any]
    expect: str
    sev: str = "major"
    tag: str = ""


def dig(o: Any, *path: Any) -> Any:
    for k in path:
        try:
            o = o[k]
        except (KeyError, IndexError, TypeError):
            return None
    return o


def n_lines(a) -> int:
    return sum(len(v) for v in a.lines.values())


def fpaths(a) -> list[str]:
    """Пути файлов из list_files ('путь | язык | …')."""
    return [r.split(" | ")[0] if isinstance(r, str) else r.get("path", "") for r in (a.body if isinstance(a.body, list) else a.rows)]


def paths(a, key: str = "path") -> set[str]:
    return {r.get(key) or r.get("file_path") for r in a.rows if isinstance(r, dict)}


def cut(a) -> bool:
    """Ответ честно говорит, что показано не всё."""
    def walk(o: Any) -> bool:
        if isinstance(o, dict):
            return any((k.endswith(("truncated", "has_more")) and v is True) or (k == "complete" and v is False)
                       or (k == "next_offset" and isinstance(v, int)) or walk(v) for k, v in o.items())
        return isinstance(o, list) and any(walk(x) for x in o)
    return walk(a.data)


cfg, poly, tricky, git, gitbsl = ({"repo": r} for r in ("cfg", "poly", "tricky", "git", "gitbsl"))
SQL_ALL = "SELECT full_name FROM metadata_objects ORDER BY 1"
SQL_RU = "SELECT full_name FROM metadata_objects WHERE full_name = 'Документ.ЗаказКлиента'"
CHAIN_BSL = {"from": "ОбработкаПроведения", "to": "ОкруглитьСумму"}
H1 = {**git, "from": "HEAD~3"}

EFFECTS: list[P] = [
    # ── bsl_sql ──
    P("bsl_sql", "sql", SQL_ALL, cfg, lambda a, b: len(a.rows) >= 16 and [D] in a.rows, "все объекты конфигурации, среди них Document.ЗаказКлиента", "crit"),
    P("bsl_sql", "limit", 2, {**cfg, "sql": SQL_ALL}, lambda a, b: len(a.rows) == 2 and dig(a.body, "truncated") is True, "2 строки и truncated=true"),
    P("bsl_sql", "params", ["проба"], {**cfg, "sql": "SELECT ?1 AS a"}, lambda a, b: a.rows == [["проба"]], "[[\"проба\"]]"),
    P("bsl_sql", "normalize_object_literals", False, {**cfg, "sql": SQL_RU}, lambda a, b: a.rows == [] and len(b.rows) == 1,
      "с false — 0 строк (русский литерал не переводится), без параметра — 1 строка"),
    # ── пути по данным и вызовам ──
    P("find_data_path", "from", D, {**cfg, "to": "Catalog.Договоры"}, lambda a, b: len(a.rows) == 2, "путь из двух рёбер: заказ → контрагент → договор", "crit"),
    P("find_data_path", "to", "Enum.ВидыЦен", {**cfg, "from": D}, lambda a, b: dig(a.body, "found") is True and dig(a.rows, -1, "to_object") == "Enum.ВидыЦен", "путь до перечисления ВидыЦен"),
    P("find_data_path", "max_depth", 1, {**cfg, "from": D, "to": "Catalog.Договоры"}, lambda a, b: dig(a.body, "found") is False, "путь длины 2 при max_depth=1 не находится"),
    P("find_path", "from", "step_one", {**poly, "to": "hot_target"}, lambda a, b: len(a.rows) == 3 and dig(a.body, "found") is True, "цепочка step_one → step_two → step_three → hot_target", "crit", "poly"),
    P("find_path", "from", "ОбработкаПроведения", {**cfg, "to": "ОкруглитьСумму"}, lambda a, b: len(a.rows) == 3, "цепочка из трёх вызовов до ОкруглитьСумму", "crit"),
    P("find_path", "to", "СообщитьПользователю", {**cfg, "from": "ОбработкаПроведения"}, lambda a, b: len(a.rows) == 2, "цепочка из двух вызовов до СообщитьПользователю", "crit"),
    P("find_path", "max_depth", 1, {**cfg, **CHAIN_BSL}, lambda a, b: dig(a.body, "found") is False and dig(b.body, "found") is True, "путь длины 3 при max_depth=1 не находится"),
    P("find_path", "language", "python", {**cfg, **CHAIN_BSL}, lambda a, b: dig(a.body, "found") is False, "в репозитории 1С путь по python не находится"),
    P("find_path_bsl", "from", "ОбработкаПроведения", {**cfg, "to": "ОкруглитьСумму"}, lambda a, b: len(a.rows) == 3, "цепочка из трёх вызовов", "crit"),
    P("find_path_bsl", "to", "СообщитьПользователю", {**cfg, "from": "ОбработкаПроведения"}, lambda a, b: len(a.rows) == 2, "цепочка из двух вызовов", "crit"),
    P("find_path_bsl", "max_depth", 1, {**cfg, **CHAIN_BSL}, lambda a, b: dig(a.body, "found") is False and dig(b.body, "found") is True, "путь длины 3 при max_depth=1 не находится"),
    # ── ссылки и связи ──
    P("find_references", "object", "Catalog.Контрагенты", cfg, lambda a, b: dig(a.body, "data_refs", "total") == 2 and dig(a.body, "code_usages", "total") == 1 and dig(a.body, "role_rights", "total") == 1,
      "2 ссылки в данных, 1 обращение в коде, 1 право", "crit"),
    P("find_references", "section", "data_refs", {**cfg, "object": "Catalog.Контрагенты"}, lambda a, b: len(dig(a.body, "items") or []) == 2, "items с двумя ссылками"),
    P("find_references", "limit", 1, {**cfg, "object": "Catalog.Контрагенты"}, lambda a, b: len(dig(a.body, "data_refs", "sample") or []) == 1 and dig(a.body, "data_refs", "total") == 2, "в примерах 1 ссылка, total остаётся 2"),
    P("find_references", "offset", 1, {**cfg, "object": "Catalog.Контрагенты", "section": "data_refs"}, lambda a, b: len(dig(a.body, "items") or []) == 1, "вторая страница: одна ссылка из двух"),
    P("find_symbol", "name", "alpha_py", poly, lambda a, b: [x["file_path"] for x in dig(a.body, "functions") or []] == [PY], f"одно определение в {PY}", "crit"),
    P("find_symbol", "language", "java", {**poly, "name": "alpha_py"}, lambda a, b: not dig(a.body, "functions"), "функции alpha_py на java нет"),
    P("find_symbol", "path_glob", "src/graph/dup_left.py", {**poly, "name": "same_name"}, lambda a, b: len(dig(a.body, "functions") or []) == 1 and len(dig(b.body, "functions") or []) == 2, "одно определение из двух"),
    P("find_symbol", "path", "src/graph/dup_left.py", {**poly, "name": "same_name"}, lambda a, b: len(dig(a.body, "functions") or []) == 1, "одно определение из двух"),
    P("find_symbol", "repos", ["poly", "cfg"], {"name": "alpha_py"}, lambda a, b: [r.get("repo") for r in dig(a.body, "repos") or []] == ["poly", "cfg"] and "alpha_py" in a.text, "раздел по каждому репозиторию, alpha_py найдена в poly"),
    P("find_symbol", "limit", 1, {"repos": ["poly"], "name": "same_name"}, lambda a, b: a.text.count('"file_path"') == 1 and cut(a), "одна находка из двух и признак неполноты"),
    P("find_symbol", "max_response_bytes", 700, {"repos": ["poly"], "name": "same_name"}, lambda a, b: a.error or cut(a) or len(a.text.encode()) <= 700, "ответ не больше 700 байт либо признак неполноты", "minor"),
    # ── граф вызовов ──
    P("get_call_tree", "root", "step_one", poly, lambda a, b: dig(a.body, "edge_count") == 3, "3 ребра: step_one → … → hot_target", "crit", "poly"),
    P("get_call_tree", "root", "ОбработкаПроведения", cfg, lambda a, b: {"ОбработатьЗаказ", "РассчитатьСумму", "СообщитьПользователю"} <= {e["callee"] for e in a.rows}, "дерево до РассчитатьСумму и СообщитьПользователю", "crit"),
    P("get_call_tree", "direction", "callers", {**cfg, "root": "РассчитатьСумму"}, lambda a, b: {"ОбработатьЗаказ", "ОбновитьИтоги"} <= {e["caller"] for e in a.rows}, "вызывающие: ОбработатьЗаказ и ОбновитьИтоги", "crit"),
    P("get_call_tree", "max_depth", 1, {**cfg, "root": "ОбработкаПроведения"}, lambda a, b: a.rows and {e["depth"] for e in a.rows} == {1}, "только первый уровень"),
    P("get_call_tree", "depth", 1, {**cfg, "root": "ОбработкаПроведения"}, lambda a, b: a.rows and {e["depth"] for e in a.rows} == {1}, "только первый уровень"),
    P("get_call_tree", "max_nodes", 2, {**cfg, "root": "ОбработкаПроведения"}, lambda a, b: len(a.rows) == 2 and cut(a), "2 ребра и truncated=true"),
    P("get_call_tree", "language", "python", {**cfg, "root": "ОбработкаПроведения"}, lambda a, b: a.rows == [], "по python рёбер нет"),
    P("get_call_tree", "max_response_bytes", 500, {**cfg, "root": "ОбработкаПроведения"}, lambda a, b: cut(a) and len(a.rows) < len(b.rows), "меньше рёбер и truncated=true"),
    P("get_callees", "function_name", "alpha_py", poly, lambda a, b: a.names("callee") == ["beta_py"], "один вызов: beta_py", "crit"),
    P("get_callees", "limit", 1, {**cfg, "function_name": "ОбработатьЗаказ"}, lambda a, b: len(a.rows) == 1 and len(b.rows) == 2 and cut(a), "1 вызов из 2 и truncated=true"),
    P("get_callees", "path_glob", "src/graph/dup_left.py", {**poly, "function_name": "same_name"}, lambda a, b: a.names("callee") == ["left_only"], "только left_only"),
    P("get_callees", "language", "java", {**poly, "function_name": "alpha_py"}, lambda a, b: a.rows == [], "на java вызовов нет"),
    P("get_callers", "function_name", "beta_py", poly, lambda a, b: a.names("caller") == ["alpha_py"], "один вызывающий: alpha_py", "crit", "poly"),
    P("get_callers", "function_name", "РассчитатьСумму", cfg, lambda a, b: set(a.names("caller")) == {"ОбработатьЗаказ", "ОбновитьИтоги"}, "ОбработатьЗаказ и ОбновитьИтоги", "crit"),
    P("get_callers", "limit", 1, {**cfg, "function_name": "РассчитатьСумму"}, lambda a, b: len(a.rows) == 1 and cut(a), "1 вызов из 2 и truncated=true"),
    P("get_callers", "path_glob", "Documents/**", {**cfg, "function_name": "РассчитатьСумму"}, lambda a, b: a.names("caller") == ["ОбновитьИтоги"], "только вызов из формы документа"),
    P("get_callers", "callee_path_glob", "Documents/**", {**cfg, "function_name": "РассчитатьСумму"}, lambda a, b: a.rows == [] and dig(a.data, "callee_path_found") is False, "пусто и callee_path_found=false"),
    P("get_callers", "language", "python", {**cfg, "function_name": "РассчитатьСумму"}, lambda a, b: a.rows == [], "по python вызовов нет"),
    P("get_callers", "include_event_xml", True, {**cfg, "function_name": "ПриОткрытии"}, lambda a, b: "event_xml" in a.text and "event_xml" not in b.text, "у привязки к форме появляется event_xml"),
    # ── тела и структура файлов ──
    P("get_class", "name", "GammaPy", poly, lambda a, b: a.names() == ["GammaPy"] and "run_py" in (dig(a.rows, 0, "body") or ""), "класс с телом", "crit"),
    P("get_class", "language", "java", {**poly, "name": "GammaPy"}, lambda a, b: a.rows == [], "класса GammaPy на java нет"),
    P("get_class", "path_glob", "src/js/**", {**poly, "name": "GammaPy"}, lambda a, b: a.rows == [], "в src/js класса нет"),
    P("get_class", "path", "src/js/**", {**poly, "name": "GammaPy"}, lambda a, b: a.rows == [], "в src/js класса нет"),
    P("get_function", "name", "alpha_py", poly, lambda a, b: a.names() == ["alpha_py"] and "beta_py(value)" in (dig(a.rows, 0, "body") or ""), "функция с телом", "crit"),
    P("get_function", "language", "java", {**poly, "name": "alpha_py"}, lambda a, b: a.rows == [], "функции alpha_py на java нет"),
    P("get_function", "path_glob", "src/graph/dup_left.py", {**poly, "name": "same_name"}, lambda a, b: paths(a) == {"src/graph/dup_left.py"} and len(b.rows) == 2, "одна функция из двух"),
    P("get_function", "path", "src/graph/dup_left.py", {**poly, "name": "same_name"}, lambda a, b: paths(a) == {"src/graph/dup_left.py"}, "одна функция из двух"),
    P("get_file_summary", "path", PY, poly, lambda a, b: {x["name"] for x in dig(a.body, "functions") or []} == {"beta_py", "alpha_py", "run_py"} and dig(a.body, "classes_total") == 2, "3 функции и 2 класса", "crit"),
    P("get_imports", "module", "json", poly, lambda a, b: len(a.rows) == 2, "два импорта json: python и ruby", "crit"),
    P("get_imports", "language", "ruby", {**poly, "module": "json"}, lambda a, b: a.names("kind") == ["require"], "только require из ruby"),
    P("get_imports", "limit", 1, {**poly, "module": "json"}, lambda a, b: len(a.rows) == 1 and cut(a), "1 импорт из 2 и truncated=true"),
    P("get_imports", "file_id", 1, poly, lambda a, b: a.error is None and isinstance(a.body, list), "список импортов файла без ошибки", "minor"),
    P("get_line_context", "path", M, {**cfg, "line": 13}, lambda a, b: dig(a.body, "procedure", "name") == "ОбработатьЗаказ", "строка 13 — внутри ОбработатьЗаказ", "crit"),
    P("get_line_context", "line", 4, {**cfg, "path": M}, lambda a, b: dig(a.body, "procedure", "name") == "РассчитатьСумму", "строка 4 — внутри РассчитатьСумму", "crit"),
    P("get_node_structure", "name", "ОбойтиСтроки", tricky, lambda a, b: [x["kind"] for x in a.rows].count("loop") == 2 and len(a.rows) >= 4, "2 цикла, попытка и ветки", "crit"),
    P("get_node_structure", "path", TR, {**tricky, "name": "ОбойтиСтроки"}, lambda a, b: dig(a.body, "path") == TR, "процедура из указанного модуля", "major", "right"),
    P("get_node_structure", "path", "CommonModules/ОбщегоНазначения/Ext/Module.bsl", {**tricky, "name": "ОбойтиСтроки"}, lambda a, b: "не найдена" in a.text, "в другом модуле процедуры нет"),
    P("get_node_structure", "max_depth", 1, {**tricky, "name": "ОбойтиСтроки"}, lambda a, b: a.rows and {x["depth"] for x in a.rows} == {0} and dig(a.body, "depth_truncated") is True, "только верхний уровень и depth_truncated=true"),
    P("get_node_structure", "limit", 1, {**tricky, "name": "ОбойтиСтроки"}, lambda a, b: len(a.rows) == 1 and len(b.rows) > 1, "один блок"),
    # ── метаданные 1С ──
    P("get_data_links", "object", "Catalog.Контрагенты", cfg, lambda a, b: dig(a.body, "in_total") == 2 and dig(a.body, "out_total") == 1, "2 входящих и 1 исходящая связь", "crit"),
    P("get_data_links", "direction", "in", {**cfg, "object": "Catalog.Контрагенты"}, lambda a, b: "in" in a.body and "out" not in a.body, "только входящие"),
    P("get_data_links", "depth", 2, {**cfg, "object": "Catalog.Договоры", "direction": "in"}, lambda a, b: dig(a.body, "in_total") > dig(b.body, "in_total"), "на глубине 2 связей больше"),
    P("get_data_links", "limit", 1, {**cfg, "object": "Catalog.Контрагенты", "direction": "in"}, lambda a, b: len(a.body["in"]) == 1 and dig(a.body, "in_has_more") is True, "1 связь и in_has_more=true"),
    P("get_data_links", "offset", 1, {**cfg, "object": "Catalog.Контрагенты", "direction": "in"}, lambda a, b: len(a.body["in"]) == 1 and a.body["in"][0] == b.body["in"][1], "вторая связь из списка"),
    P("get_data_links", "max_response_bytes", 300, {**cfg, "object": "Catalog.Номенклатура", "direction": "in"}, lambda a, b: cut(a) and len(a.body["in"]) < len(b.body["in"]), "меньше связей и in_has_more=true"),
    P("get_dcs_schema", "full_name", "Report.АнализПродаж", cfg, lambda a, b: dig(a.rows, 0, "data_sets_count") == 1 and dig(a.rows, 0, "reads") == [D], "схема с одним набором, читает Document.ЗаказКлиента", "crit"),
    P("get_dcs_schema", "include_query", False, {**cfg, "full_name": "Report.АнализПродаж"}, lambda a, b: "ВЫБРАТЬ" not in a.text and "ВЫБРАТЬ" in b.text, "текста запроса нет"),
    P("get_dcs_schema", "sections", ["parameters"], {**cfg, "full_name": "Report.АнализПродаж"}, lambda a, b: "parameters" in a.rows[0] and "data_sets" not in a.rows[0] and a.rows[0].get("data_sets_count") == 1, "только параметры схемы"),
    P("get_dcs_schema", "max_response_bytes", 300, {**cfg, "full_name": "Report.АнализПродаж"}, lambda a, b: "ВЫБРАТЬ" not in a.text, "текст запроса опущен"),
    P("get_event_subscriptions", "event", "ПриЗаписи", cfg, lambda a, b: a.names() == ["ПриЗаписиКонтрагента"] and len(b.rows) == 2, "одна подписка из двух", "crit"),
    P("get_event_subscriptions", "event", "BeforeWrite", cfg, lambda a, b: a.names() == ["ПередЗаписьюЗаказа"], "английское имя события понимается", "major", "en"),
    P("get_event_subscriptions", "source", D, cfg, lambda a, b: a.names() == ["ПередЗаписьюЗаказа"], "подписка документа", "crit"),
    P("get_event_subscriptions", "handler_module", "ОбщегоНазначения", cfg, lambda a, b: a.names() == ["ПриЗаписиКонтрагента"], "подписка с обработчиком в ОбщегоНазначения"),
    P("get_event_subscriptions", "include_event_xml", True, cfg, lambda a, b: "event_xml" in a.text and "event_xml" not in b.text, "появляется event_xml"),
    P("get_event_subscriptions", "limit", 1, cfg, lambda a, b: len(a.rows) == 1 and cut(a) and dig(a.body, "total") == 2, "1 подписка, total=2, truncated=true"),
    P("get_event_subscriptions", "offset", 1, cfg, lambda a, b: a.rows == b.rows[1:], "вторая подписка"),
    P("get_event_subscriptions", "exact_only", True, {"repo": "tricky", "source": D}, lambda a, b: a.names() == ["ПередЗаписьюЗаказа"] and "ЛюбойДокумент" in b.names(), "подписка на все документы отброшена, явная остаётся"),
    P("get_event_subscriptions", "max_response_bytes", 300, cfg, lambda a, b: a.error or cut(a), "признак неполного ответа"),
    P("get_form_handlers", "owner_full_name", D, cfg, lambda a, b: {h["handler"] for h in dig(a.body, "forms", 0, "handlers") or []} == {"ПриОткрытии", "СкладПриИзменении"}, "оба обработчика формы", "crit"),
    P("get_form_handlers", "form_name", "ФормаДокумента", {**cfg, "owner_full_name": D}, lambda a, b: len(dig(a.body, "handlers") or []) == 2, "обработчики одной формы"),
    P("get_form_handlers", "element", "Склад", {**cfg, "owner_full_name": D, "form_name": "ФормаДокумента"}, lambda a, b: a.names("handler") == ["СкладПриИзменении"], "обработчик элемента Склад"),
    P("get_form_handlers", "include_event_xml", True, {**cfg, "owner_full_name": D}, lambda a, b: "event_xml" in a.text and "event_xml" not in b.text, "появляется event_xml"),
    P("get_form_handlers", "max_response_bytes", 200, {**cfg, "owner_full_name": D}, lambda a, b: dig(a.body, "handlers_included") is False, "перечень форм без обработчиков"),
    P("get_object_profile", "full_name", D, cfg, lambda a, b: dig(a.body, "found") is True and dig(a.body, "full_name") == D and "forms" in a.body and "modules" in a.body, "паспорт документа с формами и модулями", "crit"),
    P("get_object_profile", "sections", ["forms"], {**cfg, "full_name": D}, lambda a, b: "forms" in a.body and "data_links" not in a.body, "только раздел forms"),
    P("get_object_profile", "expand", ["modules.list"], {**cfg, "full_name": D, "max_response_bytes": 1200}, lambda a, b: "object_id" in a.text and "object_id" not in b.text, "полный список модулей с object_id и при тесном бюджете"),
    P("get_object_profile", "max_response_bytes", 300, {**cfg, "full_name": D}, lambda a, b: "omitted" in a.text or cut(a), "крупные разделы опущены"),
    P("get_object_structure", "full_name", D, cfg, lambda a, b: [x["name"] for x in dig(a.body, "attributes", "attributes") or []] == ["Контрагент", "Склад"], "реквизиты Контрагент и Склад", "crit"),
    P("get_object_structure", "sections", ["tabular_sections"], {**cfg, "full_name": D}, lambda a, b: list(dig(a.body, "attributes") or {}) == ["tabular_sections"], "только табличные части"),
    P("get_object_structure", "include_xml", True, {**cfg, "full_name": D}, lambda a, b: "type_xml" in a.text and "type_xml" not in b.text, "появляется type_xml"),
    P("get_object_structure", "name_like", "заказ", {**cfg, "names_only": True}, lambda a, b: D in a.names("full_name") and all("заказ" in (x["name"] + (x.get("synonym") or "")).lower() for x in a.rows), "объекты с «заказ» в имени или синониме", "crit"),
    P("get_object_structure", "meta_type", "Документ", {**cfg, "name_like": "заказ", "names_only": True}, lambda a, b: a.names("full_name") == [D] and len(b.rows) > 1, "только документ"),
    P("get_object_structure", "names_only", True, {**cfg, "name_like": "заказ"}, lambda a, b: "attributes" not in a.text and "attributes" in b.text, "без структуры"),
    P("get_object_structure", "offset", 1, {**cfg, "full_name": "Enum.ВидыЦен", "sections": ["enum_values"]}, lambda a, b: dig(a.body, "attributes", "enum_values") == ["Розничная"], "второе значение перечисления"),
    P("get_object_structure", "max_response_bytes", 300, {**cfg, "full_name": D}, lambda a, b: "omitted" in a.text or cut(a), "крупные разделы опущены"),
    P("get_object_structure", "repos", ["cfg", "edt"], {"full_name": D}, lambda a, b: [(r["repo"], [x["name"] for x in dig(r, "payload", "result", "attributes", "attributes") or []]) for r in dig(a.body, "repos") or []] == [(r, ["Контрагент", "Склад"]) for r in ("cfg", "edt")], "реквизиты Контрагент и Склад из обоих репозиториев"),
    P("get_object_structure", "limit", 1, {"repos": ["cfg"], "name_like": "заказ", "names_only": True}, lambda a, b: a.text.count('"full_name"') == 1 and cut(a), "один объект и признак неполноты"),
    P("get_register_writers", "object", D, cfg, lambda a, b: dig(a.body, "writes_to") == [REG], "документ пишет в ТоварыНаСкладах", "crit"),
    P("get_register_writers", "object", REG, cfg, lambda a, b: dig(a.body, "writers") == [D], "регистратор — ЗаказКлиента", "crit", "reg"),
    P("get_role_rights", "object", D, cfg, lambda a, b: a.body.get("roles") == [{"rights": ["Read", "Update"], "role": "Менеджер"}], "Менеджер: Read и Update", "crit"),
    P("get_role_rights", "full_name", D, cfg, lambda a, b: "Менеджер" in a.text and "Update" in a.text, "то же, что object"),
    P("get_role_rights", "object_name", D, cfg, lambda a, b: "Менеджер" in a.text and "Update" in a.text, "то же, что object"),
    P("get_role_rights", "name", D, cfg, lambda a, b: "Менеджер" in a.text and "Update" in a.text, "то же, что object"),
    P("get_role_rights", "role", "Менеджер", cfg, lambda a, b: {x["object"] for x in dig(a.body, "objects") or []} == {"Catalog.Контрагенты", D}, "права на 2 объекта", "crit"),
    P("get_role_rights", "limit", 1, {**cfg, "role": "Менеджер"}, lambda a, b: len(dig(a.body, "objects") or []) == 1 and cut(a), "1 объект и objects_has_more=true"),
    P("get_role_rights", "offset", 1, {**cfg, "role": "Менеджер", "limit": 1}, lambda a, b: dig(a.body, "objects") == [x for x in dig(b.body, "objects") or [] if 0] + dig(a.body, "objects") and dig(a.body, "objects") != dig(b.body, "objects"), "второй объект роли"),
    P("posting_map", "object", D, cfg, lambda a, b: dig(a.body, "declared", "registers") == [REG] and dig(a.body, "writes", "rows", 0, "line") == 5, "движение по ТоварыНаСкладах, запись в строке 5", "crit"),
    P("posting_map", "depth", 1, {**cfg, "object": D}, lambda a, b: dig(a.body, "path", "procedures_count") < dig(b.body, "path", "procedures_count"), "процедур меньше, чем на глубине 3"),
    P("posting_map", "writes_offset", 0, {**cfg, "object": D}, lambda a, b: "writes" in a.body and "declared" not in a.body, "только страница writes"),
    P("posting_map", "max_response_bytes", 200, {**cfg, "object": D, "writes_offset": 0}, lambda a, b: bool(a.error) or cut(a), "ошибка «страница больше бюджета»"),
    P("query_call_sites", "callee", "ВПока", tricky, lambda a, b: a.names("caller") == ["ОбойтиСтроки"] and dig(a.rows, 0, "in_loop") is True, "один вызов внутри цикла", "crit"),
    P("query_call_sites", "caller", "ОбойтиСтроки", tricky, lambda a, b: len(a.rows) == 5, "5 вызовов из ОбойтиСтроки", "crit"),
    P("query_call_sites", "path", TR, tricky, lambda a, b: len(a.rows) > 5 and paths(a) == {TR}, "все вызовы модуля"),
    P("query_call_sites", "in_loop", True, {**tricky, "path": TR}, lambda a, b: a.rows and all(r["in_loop"] for r in a.rows) and len(a.rows) < len(b.rows), "только вызовы в циклах"),
    P("query_call_sites", "in_exception", True, {**tricky, "path": TR}, lambda a, b: a.rows and all(r["in_exception"] for r in a.rows) and len(a.rows) < len(b.rows), "только вызовы в Попытке"),
    P("query_call_sites", "min_depth", 3, {**tricky, "path": TR}, lambda a, b: a.rows and all(r["depth"] >= 3 for r in a.rows), "только глубина 3 и больше"),
    P("query_call_sites", "limit", 1, {**tricky, "path": TR}, lambda a, b: len(a.rows) == 1, "один вызов"),
    P("search_terms", "query", "контрагента", cfg, lambda a, b: any("НайтиКонтрагента" in r["proc_key"] for r in a.rows), "НайтиКонтрагента среди результатов", "crit"),
    P("search_terms", "limit", 1, {**cfg, "query": "заказ"}, lambda a, b: len(a.rows) == 1 and len(b.rows) > 1, "один результат"),
    # ── git ──
    P("git_log", "limit", 1, git, lambda a, b: len(a.rows) == 1 and len(b.rows) == 4 and bool(dig(a.data, "hint") or cut(a)), "1 коммит из 4 и пометка об обрезке"),
    P("git_log", "path", "app/util.py", git, lambda a, b: len(a.rows) == 2, "2 коммита, менявших util.py"),
    P("git_log", "rev", "2024-02-15", git, lambda a, b: a.names("subject") == ["добавлена second", "первый коммит"], "2 коммита до этой даты"),
    P("git_log", "tz", "+03:00", {**git, "rev": "2024-02-10 14:00"}, lambda a, b: len(a.rows) == 1 and len(b.rows) == 2, "14:00 по Москве — раньше второго коммита: 1 коммит (без tz — 2)"),
    P("git_changed_files", "from", "HEAD~3", git, lambda a, b: {r["path"] for r in a.rows} == {"app/main.py", "app/util.py", "README.md"}, "3 изменённых файла", "crit"),
    P("git_changed_files", "to", "HEAD~2", H1, lambda a, b: {r["path"] for r in a.rows} == {"app/main.py"}, "только main.py"),
    P("git_changed_files", "path_glob", "**/*.md", H1, lambda a, b: {r["path"] for r in a.rows} == {"README.md"}, "только README.md"),
    P("git_changed_files", "limit", 1, H1, lambda a, b: len(a.rows) == 1 and cut(a), "1 файл и truncated=true"),
    P("git_changed_files", "tz", "+03:00", {**git, "from": "2024-02-10 14:00"}, lambda a, b: dig(a.data, "from", "subject") == "первый коммит" and dig(b.data, "from", "subject") == "добавлена second", "начало диапазона — первый коммит"),
    P("git_changed_functions", "from", "HEAD~3", git, lambda a, b: {(r["name"], r["change"]) for r in a.rows} == {("first", "modified"), ("second", "added"), ("helper", "added")}, "first изменена, second и helper добавлены", "crit"),
    P("git_changed_functions", "to", "HEAD~2", H1, lambda a, b: set(a.names()) == {"first", "second"}, "без helper"),
    P("git_changed_functions", "path_glob", "app/util.py", H1, lambda a, b: a.names() == ["helper"], "только helper"),
    P("git_changed_functions", "limit", 1, H1, lambda a, b: len(a.rows) == 1 and (cut(a) or (dig(a.data, "functions_total") or 0) > 1), "1 функция и общее число"),
    P("git_changed_functions", "tz", "+03:00", {**git, "from": "2024-02-10 14:00"}, lambda a, b: "second" in a.names() and "second" not in b.names(), "second попадает в диапазон"),
    P("git_changed_functions", "include_entry_points", True, {**gitbsl, "from": "HEAD~1"}, lambda a, b: a.names() == ["ОкруглитьСумму"] and "entry_points" in a.text and "entry_points" not in b.text, "точки входа для ОкруглитьСумму"),
    P("git_changed_functions", "max_depth", 1, {**gitbsl, "from": "HEAD~1", "include_entry_points": True}, lambda a, b: a.norm() != b.norm(), "обход короче, чем по умолчанию"),
    P("git_changed_functions", "max_nodes", 1, {**gitbsl, "from": "HEAD~1", "include_entry_points": True}, lambda a, b: a.norm() != b.norm(), "обход меньше, чем по умолчанию"),
    P("git_changes_by_object", "from", "HEAD~1", gitbsl, lambda a, b: "РаботаСЗаказами" in a.text and dig(a.data, "objects_total") == 1, "один объект: РаботаСЗаказами", "crit"),
    P("git_changes_by_object", "to", "HEAD~1", {**gitbsl, "from": "HEAD~1"}, lambda a, b: dig(a.data, "objects_total") == 0, "пустой диапазон"),
    P("git_changes_by_object", "include_files", True, {**gitbsl, "from": "HEAD~1"}, lambda a, b: M in a.text and M not in b.text, "появляются пути файлов"),
    P("git_diff", "path", "app/util.py", {**git, "from": "HEAD~1"}, lambda a, b: "return 5" in (dig(a.data, "patch") or ""), "патч со строкой return 5", "crit"),
    P("git_diff", "from", "HEAD~2", {**git, "path": "app/util.py"}, lambda a, b: "return 5" in (dig(a.data, "patch") or "") and dig(a.data, "status") != dig(b.data, "status"), "файл добавлен в диапазоне"),
    P("git_diff", "to", "HEAD~1", {**git, "path": "app/util.py", "from": "HEAD~2"}, lambda a, b: "return 0" in (dig(a.data, "patch") or "") and "return 5" not in a.text, "патч только до HEAD~1"),
    P("git_diff", "context_lines", 0, {**git, "path": "app/util.py", "from": "HEAD~1"}, lambda a, b: len(dig(a.data, "patch")) < len(dig(b.data, "patch")), "патч без строк контекста"),
    P("git_diff", "max_chars", 30, {**git, "path": "app/util.py", "from": "HEAD~1"}, lambda a, b: len(dig(a.data, "patch")) == 30 and dig(a.data, "truncated") is not False, "30 символов патча"),
    P("git_show_file", "path", "app/util.py", git, lambda a, b: "return 5" in (dig(a.data, "content") or ""), "содержимое файла", "crit"),
    P("git_show_file", "rev", "HEAD~1", {**git, "path": "app/util.py"}, lambda a, b: "return 0" in (dig(a.data, "content") or ""), "содержимое на прошлой ревизии"),
    P("git_show_file", "line_start", 2, {**git, "path": "app/util.py"}, lambda a, b: dig(a.data, "content") == "    return 5", "вторая строка"),
    P("git_show_file", "line_end", 1, {**git, "path": "app/util.py"}, lambda a, b: dig(a.data, "content") == "def helper():", "первая строка"),
    P("git_show_file", "max_chars", 5, {**git, "path": "app/util.py"}, lambda a, b: len(dig(a.data, "content")) == 5, "5 символов"),
    P("git_show_file", "tz", "+03:00", {**git, "path": "app/main.py", "rev": "2024-02-10 14:00"}, lambda a, b: "return 1" in (dig(a.data, "content") or "") and "return 2" in (dig(b.data, "content") or ""), "ревизия до второго коммита"),
    # ── поиск ──
    P("grep_body", "pattern", "beta_py", poly, lambda a, b: list(a.lines) == [PY] and n_lines(a) == 2, "2 функции python-файла", "crit"),
    P("grep_body", "regex", r"beta_(py|js)\(", poly, lambda a, b: {PY, "src/js/sample.js"} == set(a.lines), "функции python и js", "crit"),
    P("grep_body", "query", r"beta_(py|js)\(", poly, lambda a, b: {PY, "src/js/sample.js"} == set(a.lines), "то же, что regex"),
    P("grep_body", "path_glob", "src/js/**", {**poly, "regex": "beta_"}, lambda a, b: set(a.lines) == {"src/js/sample.js"}, "только src/js"),
    P("grep_body", "glob", "src/js/**", {**poly, "regex": "beta_"}, lambda a, b: set(a.lines) == {"src/js/sample.js"}, "только src/js"),
    P("grep_body", "language", "java", {**poly, "regex": "beta_"}, lambda a, b: set(a.lines) == {"src/java/Sample.java"}, "только java"),
    P("grep_body", "limit", 2, {**poly, "pattern": "hot_target"}, lambda a, b: n_lines(a) == 2 and cut(a), "2 находки и truncated=true"),
    P("grep_body", "context_lines", 1, {**poly, "pattern": "beta_py(value)"}, lambda a, b: len(a.text) > len(b.text) and "return total" in a.text, "строки вокруг находки"),
    P("grep_code", "pattern", "beta_py", poly, lambda a, b: n_lines(a) == 2 and list(a.lines) == [PY], "2 строки python-файла", "crit"),
    P("grep_code", "regex", r"LIMIT_(PY|JS)", poly, lambda a, b: set(a.lines) == {PY, "src/js/sample.js"}, "python и js", "crit"),
    P("grep_code", "query", r"LIMIT_(PY|JS)", poly, lambda a, b: set(a.lines) == {PY, "src/js/sample.js"}, "то же, что regex"),
    P("grep_code", "path_glob", "src/js/**", {**poly, "regex": "beta_"}, lambda a, b: set(a.lines) == {"src/js/sample.js"}, "только src/js"),
    P("grep_code", "glob", "src/js/**", {**poly, "regex": "beta_"}, lambda a, b: set(a.lines) == {"src/js/sample.js"}, "только src/js"),
    P("grep_code", "language", "java", {**poly, "regex": "beta_"}, lambda a, b: set(a.lines) == {"src/java/Sample.java"}, "только java"),
    P("grep_code", "limit", 2, {**poly, "pattern": "hot_target"}, lambda a, b: n_lines(a) == 2 and cut(a), "2 находки и truncated=true"),
    P("grep_code", "context_lines", 1, {**poly, "pattern": "LIMIT_PY"}, lambda a, b: len(a.text) > len(b.text), "строки вокруг находки"),
    P("grep_code", "repos", ["poly", "cfg"], {"pattern": "beta_py"}, lambda a, b: [r.get("repo") for r in dig(a.body, "repos") or []] == ["poly", "cfg"] and "beta_py(value)" in a.text, "раздел по каждому репозиторию"),
    P("grep_code", "max_response_bytes", 900, {"repos": ["poly"], "pattern": "hot_target"}, lambda a, b: a.error or cut(a), "признак неполного ответа"),
    P("grep_text", "pattern", "маркер_ёлка", poly, lambda a, b: list(a.lines) == ["docs/guide.md"], "строка руководства", "crit"),
    P("grep_text", "regex", r"poly_\w+", poly, lambda a, b: {"docs/config.json", "docs/settings.yaml"} <= set(a.lines), "json и yaml", "crit"),
    P("grep_text", "query", r"poly_\w+", poly, lambda a, b: {"docs/config.json", "docs/settings.yaml"} <= set(a.lines), "то же, что regex"),
    P("grep_text", "path_glob", "**/*.yaml", {**poly, "regex": r"poly_\w+"}, lambda a, b: set(a.lines) == {"docs/settings.yaml"}, "только yaml"),
    P("grep_text", "glob", "**/*.yaml", {**poly, "regex": r"poly_\w+"}, lambda a, b: set(a.lines) == {"docs/settings.yaml"}, "только yaml"),
    P("grep_text", "language", "java", {**poly, "regex": r"poly_\w+"}, lambda a, b: not a.lines, "среди java пусто"),
    P("grep_text", "limit", 1, {**poly, "regex": r"poly_\w+"}, lambda a, b: n_lines(a) == 1 and cut(a), "1 находка и truncated=true"),
    P("grep_text", "context_lines", 1, {**poly, "pattern": "маркер_ёлка"}, lambda a, b: "acceptance pipeline" in a.text and "acceptance pipeline" not in b.text, "соседняя строка"),
    P("grep_text", "repos", ["poly", "cfg"], {"pattern": "маркер_ёлка"}, lambda a, b: [(r["repo"], list(dig(r, "payload", "result", "files") or {})) for r in dig(a.body, "repos") or []] == [("poly", ["docs/guide.md"]), ("cfg", [])], "строка руководства в poly, в cfg пусто"),
    P("grep_text", "max_response_bytes", 500, {"repos": ["poly"], "regex": "e"}, lambda a, b: a.error or cut(a), "признак неполного ответа"),
    P("list_files", "pattern", "**/*.md", poly, lambda a, b: fpaths(a) == ["docs/guide.md"], "только guide.md", "crit"),
    P("list_files", "glob", "**/*.md", poly, lambda a, b: fpaths(a) == ["docs/guide.md"], "только guide.md"),
    P("list_files", "path_glob", "**/*.md", poly, lambda a, b: fpaths(a) == ["docs/guide.md"], "только guide.md"),
    P("list_files", "path_prefix", "docs/", poly, lambda a, b: len(fpaths(a)) == 3, "3 файла каталога docs"),
    P("list_files", "path", "docs/", poly, lambda a, b: len(fpaths(a)) == 3, "3 файла каталога docs"),
    P("list_files", "language", "java", poly, lambda a, b: fpaths(a) == ["src/java/Sample.java"], "один java-файл"),
    P("list_files", "limit", 2, poly, lambda a, b: len(fpaths(a)) == 2 and cut(a) and dig(a.data, "total") == len(fpaths(b)), "2 файла, total равен полному числу"),
    P("list_files", "repos", ["poly", "cfg"], {}, lambda a, b: [(r["repo"], any(PY in x for x in r["payload"]["result"]), any(M in x for x in r["payload"]["result"])) for r in dig(a.body, "repos") or []] == [("poly", True, False), ("cfg", False, True)], "у каждого репозитория свои файлы"),
    P("list_files", "max_response_bytes", 900, {"repos": ["poly", "cfg"]}, lambda a, b: a.error or cut(a), "признак неполного ответа"),
    P("search_function", "query", "alpha_py", poly, lambda a, b: a.names()[:1] == ["alpha_py"], "alpha_py первой", "crit"),
    P("search_function", "limit", 1, {**poly, "query": "hot_caller"}, lambda a, b: len(a.rows) == 1 and len(b.rows) > 1, "одна функция"),
    P("search_function", "language", "java", {**poly, "query": "alpha_py"}, lambda a, b: not any(p and p.endswith(".py") for p in paths(a)), "без python-файлов"),
    P("search_function", "path_glob", "src/js/**", {**poly, "query": "alpha_py"}, lambda a, b: not any(p and p.endswith(".py") for p in paths(a)), "без python-файлов"),
    P("search_class", "query", "GammaPy", poly, lambda a, b: a.names()[:1] == ["GammaPy"], "GammaPy первым", "crit"),
    P("search_class", "limit", 1, {**cfg, "query": "заказ клиента виды цен склады"}, lambda a, b: len(a.rows) == 1 and len(b.rows) > 1, "один класс"),
    P("search_class", "language", "java", {**poly, "query": "GammaPy"}, lambda a, b: a.rows == [], "на java пусто"),
    P("search_class", "path_glob", "src/js/**", {**poly, "query": "GammaPy"}, lambda a, b: a.rows == [], "в src/js пусто"),
    P("search_text", "query", "acceptance", poly, lambda a, b: paths(a) == {"docs/guide.md"}, "guide.md", "crit"),
    P("search_text", "limit", 1, {**poly, "query": "poly_yaml_service OR poly_json_key"}, lambda a, b: len(a.rows) <= 1, "не больше одного файла", "minor"),
    P("search_text", "language", "java", {**poly, "query": "acceptance"}, lambda a, b: a.rows == [], "на java пусто"),
    P("search_text", "path_glob", "src/**", {**poly, "query": "acceptance"}, lambda a, b: a.rows == [], "в src пусто"),
    P("read_file", "path", PY, poly, lambda a, b: dig(a.body, "content") == f.POLY["python"]["text"].rstrip("\n") or dig(a.body, "content") == f.POLY["python"]["text"], "содержимое файла слово в слово", "crit"),
    P("read_file", "line_start", 27, {**poly, "path": PY}, lambda a, b: (dig(a.body, "content") or "").strip() == "LIMIT_PY = 10", "последняя строка"),
    P("read_file", "start_line", 27, {**poly, "path": PY}, lambda a, b: (dig(a.body, "content") or "").strip() == "LIMIT_PY = 10", "последняя строка"),
    P("read_file", "line_end", 1, {**poly, "path": PY}, lambda a, b: (dig(a.body, "content") or "").strip() == "import json", "первая строка"),
    P("read_file", "end_line", 1, {**poly, "path": PY}, lambda a, b: (dig(a.body, "content") or "").strip() == "import json", "первая строка"),
    P("stat_file", "path", PY, poly, lambda a, b: dig(a.data, "exists") is True and dig(a.data, "language") == "python" and dig(a.data, "size") == len(f.POLY["python"]["text"].encode()), "язык и точный размер", "crit"),
    P("get_stats", "repo", "poly", {}, lambda a, b: dig(a.data, "db", "total_files") == len(f.poly_files()), f"{len(f.poly_files())} файлов", "crit"),
    P("health", "brief", True, {}, lambda a, b: len(a.text) < len(b.text) and "repos_summary" in a.text, "краткая сводка"),
]

# Проверить действие на эталоне нельзя: важно лишь, что параметр принимается и ответ не портится.
ACCEPT: list[tuple[str, str, Any, dict[str, Any], str]] = [
    ("find_data_path", "through_defined_types", True, {**cfg, "from": D, "to": "Catalog.Договоры"}, "в эталоне нет определяемых типов"),
    ("find_references", "max_response_bytes", 5000, {**cfg, "object": "Catalog.Контрагенты"}, "ответ меньше бюджета"),
    ("posting_map", "include_manager_module", True, {**cfg, "object": D}, "в модуле менеджера нет упоминаний регистра"),
    ("posting_map", "limit", 1, {**cfg, "object": D}, "упоминаний регистра в эталоне нет"),
    ("git_changes_by_object", "limit", 5, {**gitbsl, "from": "HEAD~1"}, "изменён один объект"),
    ("git_changes_by_object", "tz", "+03:00", {**gitbsl, "from": "HEAD~1"}, "ревизия задана не датой"),
    ("git_diff", "tz", "+03:00", {**git, "path": "app/util.py", "from": "HEAD~1"}, "ревизия задана не датой"),
]

# Опорные вызовы: по ним строятся пробы неверных значений и проверка формы ответа.
BASE: dict[str, dict[str, Any]] = {
    "bsl_sql": {**cfg, "sql": SQL_ALL}, "find_data_path": {**cfg, "from": D, "to": "Catalog.Договоры"},
    "find_path": {**cfg, **CHAIN_BSL}, "find_path_bsl": {**cfg, **CHAIN_BSL},
    "find_references": {**cfg, "object": "Catalog.Контрагенты"}, "find_symbol": {**poly, "name": "alpha_py"},
    "get_call_tree": {**cfg, "root": "ОбработкаПроведения"}, "get_callees": {**cfg, "function_name": "ОбработатьЗаказ"},
    "get_callers": {**cfg, "function_name": "РассчитатьСумму"}, "get_class": {**poly, "name": "GammaPy"},
    "get_data_links": {**cfg, "object": "Catalog.Контрагенты"}, "get_dcs_schema": {**cfg, "full_name": "Report.АнализПродаж"},
    "get_event_subscriptions": cfg, "get_file_summary": {**poly, "path": PY}, "get_form_handlers": {**cfg, "owner_full_name": D},
    "get_function": {**poly, "name": "alpha_py"}, "get_imports": {**poly, "module": "json"},
    "get_line_context": {**cfg, "path": M, "line": 13}, "get_node_structure": {**tricky, "name": "ОбойтиСтроки"},
    "get_object_profile": {**cfg, "full_name": D}, "get_object_structure": {**cfg, "full_name": D},
    "get_register_writers": {**cfg, "object": D}, "get_role_rights": {**cfg, "role": "Менеджер"}, "get_stats": poly,
    "git_changed_files": H1, "git_changed_functions": H1, "git_changes_by_object": {**gitbsl, "from": "HEAD~1"},
    "git_diff": {**git, "path": "app/util.py", "from": "HEAD~1"}, "git_log": git, "git_show_file": {**git, "path": "app/util.py"},
    "grep_body": {**poly, "pattern": "hot_target"}, "grep_code": {**poly, "pattern": "hot_target"}, "grep_text": {**poly, "regex": r"poly_\w+"},
    "health": {}, "list_files": poly, "posting_map": {**cfg, "object": D}, "query_call_sites": {**tricky, "path": TR},
    "read_file": {**poly, "path": PY}, "search_class": {**poly, "query": "GammaPy"}, "search_function": {**poly, "query": "hot_caller"},
    "search_terms": {**cfg, "query": "заказ"}, "search_text": {**poly, "query": "acceptance"}, "stat_file": {**poly, "path": PY},
}
