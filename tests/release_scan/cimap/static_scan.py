"""Разбор исходников code-index-mcp без компиляции.

Список инструментов НЕ зашит: он читается из кода, поэтому новый инструмент или
параметр появится на карте сам. Для каждого инструмента строится путь
«параметр → обработчик → функции → таблицы SQLite → кто эти таблицы пишет».
"""

from __future__ import annotations

import re
from bisect import bisect_right
from pathlib import Path
from typing import Any

# Имена, которые есть у всего на свете: переход по ним дал бы ложные связи.
GENERIC = set("""new get from into default fmt clone len push insert open next as_str to_string iter map collect name
description run call execute read write parse is_empty contains remove take unwrap ok err some none format json vec
as_ref as_deref unwrap_or filter min max clamp trim split join extend sort sort_by drop send recv lock spawn main
with and_then ok_or map_err from_str to_owned to_vec keys values entry or_insert begin commit prepare query_map
query_row execute_batch step path file line id kind text start stop init close flush wait build update delete add
applicable_languages input_schema has_complete_input_schema conn storage repo limit error warn info debug trace
into_iter chars bytes find position last first count sum any all rev zip enumerate skip chain fold retain
eq cmp partial_cmp hash deref index set status result data value key""".split())

SQL_READ = re.compile(r"\b(?:FROM|JOIN)\s+\"?([a-z_][a-z0-9_]*)", re.I)
SQL_WRITE = re.compile(r"\b(?:INSERT(?:\s+OR\s+\w+)?\s+INTO|REPLACE\s+INTO|UPDATE(?:\s+OR\s+\w+)?|DELETE\s+FROM)\s+\"?([a-z_][a-z0-9_]*)", re.I)
SQL_CREATE = re.compile(r"CREATE\s+(VIRTUAL\s+)?TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?\"?([a-z_][a-z0-9_]*)\"?\s*(?:USING\s+\w+\s*)?\(", re.I)


def mask(src: str) -> tuple[str, list[tuple[int, int, str]], list[tuple[int, int, str]]]:
    """Заменить пробелами комментарии и содержимое строк, сохранив позиции.

    Возвращает (маска, строки [(нач, кон, текст)], комментарии [(нач, кон, текст)]).
    """
    out = list(src)
    strings, comments = [], []
    i, n = 0, len(src)

    def blank(a: int, b: int) -> None:
        for k in range(a, b):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        c = src[i]
        if c == "/" and src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            comments.append((i, j, src[i:j]))
            blank(i, j)
            i = j
        elif c == "/" and src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth += 1
                    j += 2
                elif src.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            comments.append((i, j, src[i:j]))
            blank(i, j)
            i = j
        elif c in "rb" and re.match(r"(?:br|r|b)#*\"", src[i:i + 12]) and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            m = re.match(r"(br|r|b)(#*)\"", src[i:i + 12])
            begin = i + m.end()
            if "r" in m.group(1):
                j = src.find('"' + m.group(2), begin)
                j = n if j < 0 else j
                end = j + 1 + len(m.group(2))
            else:
                j = begin
                while j < n and src[j] != '"':
                    j += 2 if src[j] == "\\" else 1
                end = j + 1
            strings.append((begin, j, src[begin:j]))
            blank(begin, min(j, n))
            i = end
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            text = re.sub(r"\\\n\s*", "", src[i + 1:j]).replace('\\"', '"').replace("\\n", "\n").replace("\\\\", "\\")
            strings.append((i + 1, j, text))
            blank(i + 1, min(j, n))
            i = j + 1
        elif c == "'":
            m = re.match(r"'(\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^\\'\n])'", src[i:i + 14])
            if m:
                blank(i + 1, i + m.end() - 1)
                i += m.end()
            else:
                i += 1
        else:
            i += 1
    return "".join(out), strings, comments


def match_brace(masked: str, pos: int) -> int:
    """Позиция за закрывающей скобкой для '{' в pos."""
    depth = 0
    for m in re.compile(r"[{}]").finditer(masked, pos):
        depth += 1 if m.group() == "{" else -1
        if depth == 0:
            return m.end()
    return len(masked)


class Source:
    def __init__(self, path: Path, rel: str):
        self.rel = rel
        self.text = path.read_text(encoding="utf-8", errors="replace").replace("\r\n", "\n")
        self.masked, self.strings, self.comments = mask(self.text)
        self.nl = [i for i, ch in enumerate(self.text) if ch == "\n"]
        self.crate = rel.split("/")[1] if rel.startswith("crates/") else ""
        self.tests = []
        for m in re.finditer(r"#\[cfg\((?:all\()?test\b[^\]]*\]\s*(?:#\[[^\]]*\]\s*)*(?:pub\s+)?mod\s+\w+\s*\{", self.masked):
            self.tests.append((m.start(), match_brace(self.masked, m.end() - 1)))
        for m in re.finditer(r"#\[(?:\w+::)*test\b[^\]]*\]\s*(?:#\[[^\]]*\]\s*)*(?:pub\s+)?(?:async\s+)?fn\s+\w+[^{;]*\{", self.masked):
            if not any(a <= m.start() < b for a, b in self.tests):
                self.tests.append((m.start(), match_brace(self.masked, m.end() - 1)))
        self.is_test_file = "/tests/" in rel or rel.endswith("_test.rs") or rel.endswith("/tests.rs")

    def line(self, pos: int) -> int:
        return bisect_right(self.nl, pos - 1) + 1

    def in_test(self, pos: int) -> bool:
        return self.is_test_file or any(a <= pos < b for a, b in self.tests)

    def strings_in(self, a: int, b: int) -> list[tuple[int, str]]:
        return [(s, t) for s, e, t in self.strings if a <= s < b]

    def doc_before(self, pos: int) -> str:
        """Комментарий-документация `///` непосредственно перед позицией."""
        lines = self.text[:pos].split("\n")[:-1]
        doc: list[str] = []
        for ln in reversed(lines):
            s = ln.strip()
            if s.startswith("///"):
                doc.append(s[3:].strip())
            elif s.startswith("#[") or s.endswith(")]"):
                continue
            else:
                break
        return " ".join(reversed(doc))


class Func:
    __slots__ = ("name", "src", "start", "end", "body", "sig", "owner", "test")

    def __init__(self, name, src, start, body, end, sig, owner, test):
        self.name, self.src, self.start, self.body, self.end = name, src, start, body, end
        self.sig, self.owner, self.test = sig, owner, test

    @property
    def key(self) -> str:
        return f"{self.src.rel}:{self.src.line(self.start)}"

    def ref(self) -> dict[str, Any]:
        return {"name": (self.owner + "::" if self.owner else "") + self.name, "file": self.src.rel,
                "line": self.src.line(self.start), "end": self.src.line(self.end - 1)}


FN_RE = re.compile(r"(?<![\w])fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*(?=[<(])")
IMPL_RE = re.compile(r"(?<![\w])impl\b(?:\s*<[^{;]*?>)?\s+([^{;]*?)\{")


def functions(src: Source) -> list[Func]:
    impls = []
    for m in IMPL_RE.finditer(src.masked):
        head = m.group(1).split(" where ")[0]
        target = head.split(" for ")[-1].strip()
        impls.append((m.end() - 1, match_brace(src.masked, m.end() - 1), re.split(r"[<\s]", target)[0].split("::")[-1]))
    out = []
    for m in FN_RE.finditer(src.masked):
        # тело — первая '{' на нулевой глубине скобок; ';' раньше неё — объявление
        depth, pos, body = 0, m.end(), -1
        while pos < len(src.masked):
            ch = src.masked[pos]
            if ch in "([":
                depth += 1
            elif ch in ")]":
                depth -= 1
            elif ch == "{" and depth == 0:
                body = pos
                break
            elif ch == ";" and depth == 0:
                break
            pos += 1
        if body < 0:
            continue
        owner = ""
        for a, b, t in impls:
            if a < m.start() < b:
                owner = t
        out.append(Func(m.group(1), src, m.start(), body, match_brace(src.masked, body),
                        src.masked[m.start():body], owner, src.in_test(m.start())))
    return out


def struct_params(src: Source) -> dict[str, dict[str, Any]]:
    """Структуры параметров: {имя: {fields: {поле: {doc, alias, type, line}}, flatten: [типы]}}."""
    out = {}
    for m in re.finditer(r"struct\s+(\w+)\s*(?:<[^>{]*>)?\s*\{", src.masked):
        if src.in_test(m.start()):
            continue
        end = match_brace(src.masked, m.end() - 1)
        fields, flatten = {}, []
        prev = m.end()
        for f in re.finditer(r"(?:pub(?:\([^)]*\))?\s+)?((?:r#)?\w+)\s*:\s*([^,}]+(?:<[^}]*?>)?)\s*(?:,|(?=\}))", src.masked[m.end():end - 1] + "}"):
            pos = m.end() + f.start()
            attrs = src.text[prev:pos]
            prev = m.end() + f.end()
            name, typ = f.group(1).removeprefix("r#"), f.group(2).strip()
            if "flatten" in attrs:
                flatten.append(re.sub(r".*[<:]", "", typ).strip("> "))
                continue
            rename = re.search(r'rename\s*=\s*"([^"]+)"', attrs)
            fields[rename.group(1) if rename else name] = {
                "field": name, "type": " ".join(typ.split()), "line": src.line(pos),
                "alias": re.findall(r'alias\s*=\s*"([^"]+)"', attrs), "doc": src.doc_before(pos)}
        out[m.group(1)] = {"fields": fields, "flatten": flatten, "file": src.rel, "line": src.line(m.start())}
    return out


class Project:
    def __init__(self, root: Path):
        self.root = root
        self.sources: list[Source] = []
        for path in sorted((root / "crates").rglob("*.rs")):
            rel = path.relative_to(root).as_posix()
            if "/target/" not in rel and "-guard/" not in rel:
                self.sources.append(Source(path, rel))
        self.funcs: list[Func] = [f for s in self.sources for f in functions(s)]
        self.by_name: dict[str, list[Func]] = {}
        for f in self.funcs:
            if not f.test:
                self.by_name.setdefault(f.name, []).append(f)
        self.structs: dict[str, dict] = {}
        for s in self.sources:
            for k, v in struct_params(s).items():
                self.structs.setdefault(k, v)
        self.tables = self._tables()

    # ── таблицы ────────────────────────────────────────────────────────────
    def _tables(self) -> dict[str, dict[str, Any]]:
        out: dict[str, dict[str, Any]] = {}
        for s in sorted(self.sources, key=lambda s: (not s.rel.endswith("schema.rs"), "migrat" in s.rel, s.rel)):
            for start, _e, text in s.strings:
                if s.in_test(start) or "CREATE" not in text.upper():
                    continue
                for m in SQL_CREATE.finditer(text):
                    name = m.group(2)
                    if name.startswith(("tmp_", "temp_", "new_", "old_")) or name in out or re.search(r"_(new|old|tmp)$", name):
                        continue
                    if re.search(r"TEMP(ORARY)?\s+TABLE", text[max(0, m.start() - 5):m.end()], re.I):
                        continue
                    out[name] = {"kind": "fts" if m.group(1) else "table", "file": s.rel,
                                 "line": s.line(start + text[:m.start()].count("\n") * 0) + text[:m.start()].count("\n"),
                                 "readers": [], "writers": []}
        for f in self.funcs:
            if f.test:
                continue
            reads, writes = self._sql(f, out)
            for t in reads:
                out[t]["readers"].append(f.ref())
            for t in writes:
                out[t]["writers"].append(f.ref())
        return out

    def _sql(self, f: Func, tables: dict | None = None) -> tuple[set[str], set[str]]:
        tables = self.tables if tables is None else tables
        reads: set[str] = set()
        writes: set[str] = set()
        for _p, text in f.src.strings_in(f.body, f.end):
            writes |= {t for t in SQL_WRITE.findall(text) if t in tables}
            reads |= {t for t in SQL_READ.findall(re.sub(r"DELETE\s+FROM", "DELETE", text, flags=re.I)) if t in tables}
        return reads, writes

    # ── граф вызовов внутри проекта ───────────────────────────────────────
    def callees(self, f: Func) -> list[Func]:
        found: dict[str, Func] = {}
        body = f.src.masked[f.body:f.end]
        for m in re.finditer(r"((?:\w+::)*)(\.)?\b([a-z_][a-z0-9_]*)\s*(?:::<[^>]*>)?\(", body):
            name = m.group(3)
            if (name in GENERIC and not m.group(1)) or name not in self.by_name:
                continue
            cands = self.by_name[name]
            qual = [q for q in m.group(1).split("::") if q]
            if qual:
                last = qual[-1]
                pick = [c for c in cands if c.owner == last or (last == "Self" and c.owner == f.owner)
                        or c.src.rel.endswith((f"/{last}.rs", f"/{last}/mod.rs"))
                        or f"/{last}/" in c.src.rel]
                cands = pick or [c for c in cands if last in ("crate", "super", "self")]
            elif m.group(2):
                cands = [c for c in cands if c.owner]
            cands = [c for c in cands if c is not f]
            same = [c for c in cands if c.src is f.src] or [c for c in cands if c.src.crate == f.src.crate] or cands
            if 0 < len(same) <= 3:
                for c in same:
                    found[c.key] = c
        return list(found.values())

    def reach(self, start: list[Func], depth: int = 5, cap: int = 160) -> list[tuple[Func, int]]:
        seen = {f.key: (f, 0) for f in start}
        level = list(start)
        for d in range(1, depth + 1):
            nxt = []
            for f in level:
                for c in self.callees(f):
                    if c.key not in seen and len(seen) < cap:
                        seen[c.key] = (c, d)
                        nxt.append(c)
            level = nxt
        return list(seen.values())

    # ── инструменты ───────────────────────────────────────────────────────
    def params_of(self, struct: str) -> dict[str, dict]:
        st = self.structs.get(struct)
        if not st:
            return {}
        out = {}
        for t in st["flatten"]:
            out.update(self.params_of(t))
        for name, meta in st["fields"].items():
            out[name] = dict(meta, file=st["file"], struct=struct)
        return out

    def tools(self) -> dict[str, dict[str, Any]]:
        tools: dict[str, dict[str, Any]] = {}
        for s in self.sources:
            for m in re.finditer(r"#\[tool\(", s.masked):
                if s.in_test(m.start()):
                    continue
                f = next((x for x in sorted((x for x in self.funcs if x.src is s and x.start > m.start()),
                                            key=lambda x: x.start)), None)
                if not f:
                    continue
                desc = " ".join(t for _p, t in s.strings_in(m.start(), f.start))
                st = re.search(r"Parameters<\s*(\w+)", f.sig)
                tools[f.name] = {"origin": "core", "handler": f.ref(), "_funcs": [f], "description": desc,
                                 "struct": st.group(1) if st else None}
        for s in self.sources:
            fs = [f for f in self.funcs if f.src is s and not f.test]
            for m in re.finditer(r"impl\s+(?:[\w:]+::)?IndexTool\s+for\s+(\w+)", s.masked):
                if s.in_test(m.start()):
                    continue
                end = match_brace(s.masked, s.masked.find("{", m.end()))
                own = {f.name: f for f in fs if m.start() < f.start < end}
                name = next((t for _p, t in s.strings_in(own["name"].body, own["name"].end)), None) if "name" in own else None
                if not name and "name" in own:
                    const = re.search(r"\{\s*(?:Self::)?([A-Z_]+)\s*\}", s.masked[own["name"].body:own["name"].end])
                    if const:
                        cm = re.search(r"const\s+" + const.group(1) + r"\b[^=]*=\s*\"", s.masked)
                        name = next((t for p, t in s.strings_in(cm.end(), cm.end() + 200)), None) if cm else None
                if not name:
                    continue
                run = own.get("execute")
                schema = own.get("input_schema")
                props = []
                if schema:
                    props = [t for _p, t in s.strings_in(schema.body, schema.end)]
                desc = " ".join(t for _p, t in s.strings_in(own["description"].body, own["description"].end)) if "description" in own else ""
                tools[name] = {"origin": "1c", "handler": (run or own["name"]).ref(), "_funcs": [run] if run else [],
                               "_schema": schema, "_props": props, "description": desc, "struct": None}
        return tools

    def param_reads(self, tool: dict[str, Any], names: list[str]) -> dict[str, dict[str, Any]]:
        """Где в коде читается каждый параметр. {параметр: {read: bool, at: "file:line"}}."""
        out: dict[str, dict[str, Any]] = {}
        if not tool["_funcs"]:
            return out
        near = [f for f, d in tool["_reach"] if d <= 2]
        if tool["struct"]:
            fields = self.params_of(tool["struct"])
            typed = {tool["struct"]} | {v["struct"] for v in fields.values()}
            handler = tool["_funcs"][0]
            bm = re.search(r"Parameters\(\s*(?:mut\s+)?(\w+)\s*\)", handler.sig)
            bind = bm.group(1) if bm else r"\w+"
            for name in names:
                meta = fields.get(name)
                if not meta:
                    continue
                fld, at = meta["field"], None
                h = handler.src.masked[handler.body:handler.end]
                m = re.search(r"\b" + bind + r"(?:\s*\.\s*\w+)*?\s*\.\s*(?:r#)?" + re.escape(fld) + r"\b(?!\s*\()", h)
                if m:
                    at = f"{handler.src.rel}:{handler.src.line(handler.body + m.start())}"
                for f in near:
                    if at:
                        break
                    if f is handler or not (f.owner in typed or any(t in f.sig for t in typed)):
                        continue
                    m = re.search(r"\.\s*(?:r#)?" + re.escape(fld) + r"\b(?!\s*\()|\b(?:" + "|".join(sorted(typed))
                                  + r")\s*\{[^{}]*\b" + re.escape(fld) + r"\b[^{}]*\}", f.src.masked[f.body:f.end])
                    if m:
                        at = f"{f.src.rel}:{f.src.line(f.body + m.start())}"
                out[name] = {"read": bool(at), "at": at, "declared": f"{meta['file']}:{meta['line']}",
                             "alias": meta["alias"], "doc": meta["doc"]}
            return out
        schema = tool.get("_schema")
        for name in names:
            at, decl = None, None
            if schema:
                pos = next((p for p, t in schema.src.strings_in(schema.body, schema.end) if t == name), None)
                decl = f"{schema.src.rel}:{schema.src.line(pos)}" if pos else None
            for f, _d in tool["_reach"]:
                if f.name in ("input_schema", "description") or f.src.crate != "bsl-extension":
                    continue
                pos = next((p for p, t in f.src.strings_in(f.body, f.end) if t == name), None)
                if pos is not None:
                    at = f"{f.src.rel}:{f.src.line(pos)}"
                    break
            if not at and schema:
                inside = [(f.start, f.end) for f in self.funcs if f.src is schema.src]
                pos = next((s for s, _e, x in schema.src.strings if x == name and not schema.src.in_test(s)
                            and not any(a <= s < b for a, b in inside)), None)
                at = f"{schema.src.rel}:{schema.src.line(pos)}" if pos else None
            generic = next((f for f, _d in tool["_reach"] if f.name == "object_value"), None)
            if not at and generic and name not in ("repo", "repos"):
                at = f"{generic.src.rel}:{generic.src.line(generic.start)}"
            out[name] = {"read": bool(at), "at": at, "declared": decl, "alias": [], "doc": ""}
        return out


RAW_ERROR = re.compile(r"^\{\{\s*\"error\"\s*:\s*\"[^\"]*\{[^}]*\}")


def scan(root: Path, live_tools: dict[str, list[str]] | None = None, prj: Project | None = None) -> dict[str, Any]:
    """Полный разбор. live_tools — {инструмент: [параметры]} из tools/list."""
    prj = prj or Project(root)
    tools = prj.tools()
    test_text = "\n".join(s.text[a:b] for s in prj.sources for a, b in (s.tests or [])) + "\n".join(
        s.text for s in prj.sources if s.is_test_file)
    ext_tests = "\n".join(p.read_text(encoding="utf-8", errors="replace") for d in ("tests", "scripts") for p in
                          (root / d).rglob("*") if p.is_file() and p.suffix in {".py", ".rs", ".sh", ".ps1"} and "release_scan" not in p.relative_to(root).parts) if root.exists() else ""
    docs = {}
    for p in [*root.glob("*.md"), *(root / "docs").rglob("*.md")]:
        docs[p.relative_to(root).as_posix()] = p.read_text(encoding="utf-8", errors="replace")

    out_tools = {}
    raw_errors = []
    for s in prj.sources:
        for f in (x for x in prj.funcs if x.src is s and not x.test):
            for pos, text in s.strings_in(f.body, f.end):
                if RAW_ERROR.match(text.strip()) and re.search(r"format!\(\s*$", s.masked[max(0, pos - 40):pos - 1].rstrip('"') + ""):
                    raw_errors.append({"file": s.rel, "line": s.line(pos), "func": f.name, "text": text[:90]})
    raw_funcs = {(e["file"], e["func"]) for e in raw_errors}

    for name, t in sorted(tools.items()):
        t["_reach"] = prj.reach(t["_funcs"]) if t["_funcs"] else []
        reads: dict[str, dict] = {}
        writes: set[str] = set()
        for f, d in t["_reach"]:
            r, w = prj._sql(f)
            for x in r:
                reads.setdefault(x, {"at": f.key, "func": f.name, "depth": d})
            writes |= w
        names = [p for p in (live_tools or {}).get(name, []) if p not in ("repo", "repos")] or (list(prj.params_of(t["struct"])) if t["struct"] else
                                                 [p for p in t.get("_props", []) if re.fullmatch(r"[a-z_]+", p)])
        chain = [dict(f.ref(), depth=d) for f, d in t["_reach"] if d <= 3 and
                 not f.src.rel.endswith(("federation/dispatcher.rs",))][:24]
        word = re.compile(r"\b" + re.escape(name) + r"\b")
        out_tools[name] = {
            "origin": t["origin"], "handler": t["handler"], "description": t["description"], "chain": chain,
            "tables": reads, "params": prj.param_reads(t, names),
            "tests": len(word.findall(test_text)), "ext_tests": len(word.findall(ext_tests)),
            "docs": sorted(k for k, v in docs.items() if word.search(v)),
            "raw_errors": sorted({f"{f.src.rel}:{e['line']}" for f, d in t["_reach"] if d <= 2 and (f.src.rel, f.name) in raw_funcs
                                  for e in raw_errors if e["file"] == f.src.rel and e["func"] == f.name}),
        }
    acceptance = root / "tests/mcp_full_acceptance.py"
    known = set()
    if acceptance.is_file():
        for m in re.finditer(r"^\w*TOOLS\w*[^=\n]*=\s*[\[({](.*?)[\])}]", acceptance.read_text(encoding="utf-8"), re.S | re.M):
            known |= set(re.findall(r"[\"'](\w+)[\"']", m.group(1)))
    return {
        "tools": out_tools,
        "tables": {k: {"kind": v["kind"], "file": v["file"], "line": v["line"],
                       "writers": _uniq(v["writers"]), "readers": len(v["readers"])} for k, v in sorted(prj.tables.items())},
        "raw_errors": raw_errors,
        "acceptance_missing": sorted(set(out_tools) - known) if known else [],
    }


def _uniq(refs: list[dict]) -> list[dict]:
    seen, out = set(), []
    for r in refs:
        k = (r["file"], r["name"])
        if k not in seen:
            seen.add(k)
            out.append(r)
    return out[:12]
