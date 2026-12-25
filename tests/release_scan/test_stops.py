"""Что останавливает выпуск, а что нет. Без сервера и сети: python -m unittest discover tests/release_scan"""

from __future__ import annotations

import argparse
import contextlib
import copy
import hashlib
import http.client
import http.server
import io
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.request
from pathlib import Path
from unittest import mock

import scan
from cimap import fixtures, index_checks, release, report, truth, whole
from cimap.effects import BASE
from cimap.lab import Answer, Lab, fields
from cimap.server import Down, McpClient, Stand, free_port, run_cli


def check(cid: str, status: str = "pass", **kw) -> dict:
    return {"id": cid, "title": cid, "status": status, "tool": None, "param": None, "area": "answer", "sev": "major", "cause": cid, "actual": "", **kw}


def rep(version: str, *checks: dict) -> dict:
    schema = {"t": {"description": "", "required": ["q"], "params": {p: {"type": "string", "description": "", "enum": []} for p in ("q", "tz")}}}
    answer = {"tool": "t", "args": {}, "answer": "{}", "fields": ["rows", "rows[].line", "rows[].path"]}
    return {"version": version, "version_line": version, "platform": "", "date": "", "calls": 1, "seconds": 1, "static": {},
            "checks": [check("server.alive"), *checks], "schema": schema, "answers": {"t {}": answer}, "index": {}}


def gate(old: dict, *runs: dict) -> tuple[int, dict, str]:
    """Весь путь до кода возврата, только вместо прогонов сервера готовые отчёты: (код, отчёт, сводка)."""
    with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(io.TextIOWrapper(io.BytesIO(), encoding="utf-8")) as out:
        base = Path(tmp) / "old.json"
        base.write_text(json.dumps(old), encoding="utf-8")
        with mock.patch.object(sys, "argv", ["scan.py", "--binary", sys.executable, "--baseline", str(base), "--out", tmp]), \
                mock.patch.object(release, "binary_version", return_value="1.1.0"), mock.patch.object(scan, "scan", side_effect=copy.deepcopy(runs)) as scans:
            code = scan.main()
        if scans.call_count != len(runs):
            raise AssertionError(f"прогонов {scans.call_count}, а не {len(runs)}")
        out.seek(0)
        return code, json.loads((Path(tmp) / "1.1.0-local/report.json").read_text(encoding="utf-8")), out.read()


CRASH = dict(status="fail", cause="scanner-crash", actual="AttributeError")


class Stops(unittest.TestCase):
    def setUp(self) -> None:
        self.old = rep("1.0.0", check("a"), check("b"), check("t.tz.type", tool="t", param="tz"))
        self.new = copy.deepcopy(self.old)
        self.new["version"] = "1.1.0-local"

    def why(self, accept: tuple = ()) -> dict:
        return scan.stops(self.new, self.old, report.compare(self.new, self.old), list(accept))[1]

    def drop(self, cid: str) -> None:
        self.new["checks"] = [c for c in self.new["checks"] if c["id"] != cid]

    def test_same(self) -> None:
        self.assertEqual(self.why(), {})

    def test_regressed(self) -> None:
        self.new["checks"][1]["status"] = "fail"
        self.assertEqual(set(self.why()), {"a"})

    def test_old_failure_does_not_stop(self) -> None:
        for r in (self.old, self.new):
            r["checks"][1]["status"] = "fail"
        self.assertEqual(self.why(), {})

    def test_vanished(self) -> None:
        self.drop("b")
        self.assertEqual(set(self.why()), {"b"})

    def test_param_gone_is_named_once(self) -> None:
        del self.new["schema"]["t"]["params"]["tz"]
        self.drop("t.tz.type")
        self.assertEqual(set(self.why()), {"schema.t.tz"})

    def test_type_and_required(self) -> None:
        self.new["schema"]["t"]["params"]["tz"]["type"] = "integer"
        self.new["schema"]["t"]["required"].append("tz")
        self.assertEqual(self.why(), {"schema.t.tz": "изменилось: тип; стал обязательным"})

    def test_requirement_lifted_does_not_stop(self) -> None:
        self.old["checks"].append(check("t.q.required", tool="t", param="q"))
        self.new["schema"]["t"]["required"] = []
        self.assertEqual(self.why(), {})

    def test_enum(self) -> None:
        was, now = (r["schema"]["t"]["params"]["tz"] for r in (self.old, self.new))
        was["enum"], now["enum"] = ["a", "b"], ["a", "b", "c"]
        self.assertEqual(self.why(), {}, "новое значение никому не мешает")
        now["enum"] = ["a"]
        self.assertEqual(self.why(), {"schema.t.tz": "больше не принимает: b"})

    def test_enum_lifted_does_not_stop(self) -> None:
        self.old["schema"]["t"]["params"]["tz"]["enum"] = ["a", "b"]
        self.old["checks"].append(check("t.tz.enum", tool="t", param="tz"))
        self.assertEqual(self.why(), {})

    def test_new_requirement_explains_lost_checks(self) -> None:
        self.new["schema"]["t"]["required"].append("tz")
        self.old["checks"].append(check("t.q.type", tool="t", param="q"))
        self.assertEqual(set(self.why()), {"schema.t.tz"})

    def test_tool_gone(self) -> None:
        self.new["schema"] = {}
        self.drop("t.tz.type")
        self.assertEqual(set(self.why()), {"schema.t"})

    def test_new_optional_param_does_not_stop(self) -> None:
        self.new["schema"]["t"]["params"]["extra"] = {"type": "string", "description": "", "enum": []}
        self.assertEqual(self.why(), {})

    def test_field_gone(self) -> None:
        self.new["answers"]["t {}"]["fields"] = ["rows", "rows[].path"]
        self.assertEqual(set(self.why()), {"field.t.rows[].line"})
        self.new["answers"]["t {}"]["fields"] = ["items"]
        self.assertEqual(set(self.why()), {"field.t.rows"})

    def test_all_fields_gone(self) -> None:
        self.new["answers"]["t {}"]["fields"] = []
        self.assertEqual(set(self.why()), {"field.t.rows"})

    def test_field_moved_to_another_answer(self) -> None:
        """Раньше поле a было только в первом ответе, теперь только во втором: из инструмента оно не пропало."""
        for r, one, two in ((self.old, ["a"], []), (self.new, [], ["a"])):
            r["answers"] = {f"t {n}": {"tool": "t", "args": {"n": n}, "answer": "{}", "fields": f} for n, f in ((1, one), (2, two))}
        self.assertEqual(self.why(), {})
        self.old["answers"], self.new["answers"] = self.new["answers"], self.old["answers"]
        self.assertEqual(self.why(), {}, "и в обратную сторону")
        for a in self.new["answers"].values():
            a["fields"] = []
        self.assertEqual(set(self.why()), {"field.t.a"}, "нет ни в одном из двух")

    def test_failed_answer_has_no_fields(self) -> None:
        self.new["answers"]["t {}"]["fields"] = None
        self.assertEqual(self.why(), {})

    def test_check_broken_by_answer(self) -> None:
        self.new["checks"].append(check("scanner.crash.f.1", **CRASH))
        self.assertEqual(set(self.why()), {"scanner.crash.f.1"})
        self.old["checks"].append(check("scanner.crash.f.1", **CRASH))
        self.assertEqual(self.why(), {}, "сломана и на прошлой версии: дело в сканере")

    def test_source_checks_do_not_stop(self) -> None:
        self.new["checks"].append(check("scanner.crash.f.1", **CRASH, area="source"))
        self.old["checks"] += [check(i, area="source") for i in ("t.read", "t.docs", "t.source")]
        self.new["checks"] += [check("t.read", "fail", area="source"), check("t.source", "skip", area="source")]
        self.assertEqual(self.why(), {})

    def test_skip_is_named_once(self) -> None:
        """Проверку пропускают и из-за сбоя, который уже назван: у того же параметра или на прошлом шаге сценария."""
        self.old["checks"].append(check("t.tz.effect", tool="t", param="tz"))
        self.new["checks"][3]["status"] = "skip"
        self.new["checks"].append(check("t.tz.effect", "fail", tool="t", param="tz"))
        self.assertEqual(set(self.why()), {"t.tz.effect"})
        self.new["checks"].pop()
        del self.new["schema"]["t"]["params"]["tz"]
        self.assertEqual(set(self.why()), {"schema.t.tz"})

    def test_source_failure_does_not_excuse_a_skip(self) -> None:
        """Сбой в разборе исходников выпуск не останавливает, значит и соседнюю пропажу прятать не должен."""
        self.old["checks"].append(check("t.tz.read", tool="t", param="tz", area="source"))
        self.new["checks"][3]["status"] = "skip"
        self.new["checks"].append(check("t.tz.read", "fail", tool="t", param="tz", area="source"))
        self.assertEqual(set(self.why()), {"t.tz.type"})

    def test_accepted(self) -> None:
        del self.new["schema"]["t"]["params"]["tz"]
        self.drop("t.tz.type")
        entry = {"id": "schema.t.tz", "baseline": "1.0.0", "reason": "не нужен"}
        self.assertEqual(self.why((entry,)), {})
        self.assertEqual(self.new["verdict"]["accepted"], {"schema.t.tz": "не нужен"})
        self.assertEqual(set(self.why(({**entry, "baseline": "0.9.0"},))), {"schema.t.tz"}, "запись для другой версии")


class TwoRuns(unittest.TestCase):
    def test_incompatible_schema_once_and_twice(self) -> None:
        old = rep("1.0.0", check("a"), check("t.tz.type", tool="t", param="tz"))
        old["schema"]["t"]["params"]["tz"]["enum"] = ["x", "y"]
        full, shaky = copy.deepcopy(old), copy.deepcopy(old)
        shaky["checks"][1]["status"] = "fail"

        def change(what: str) -> dict:
            r = copy.deepcopy(old)
            tool = r["schema"]["t"]
            if what == "инструмент":
                r["schema"], r["checks"] = {}, r["checks"][:-1]
            elif what == "параметр":
                del tool["params"]["tz"], r["checks"][-1]
            elif what == "обязательный":
                tool["required"].append("tz")
            elif what == "новый обязательный":
                tool["params"]["new"] = {"type": "string", "description": "", "enum": []}
                tool["required"].append("new")
            else:
                tool["params"]["tz"].update({"type": "integer"} if what == "тип" else {"enum": ["x"]})
            return r
        for what, cid in (("инструмент", "schema.t"), ("параметр", "schema.t.tz"), ("тип", "schema.t.tz"), ("значение", "schema.t.tz"), ("обязательный", "schema.t.tz"), ("новый обязательный", "schema.t.new")):
            bad = change(what)
            with self.subTest(what):
                code, _new, text = gate(old, bad, bad)
                self.assertEqual(code, 1, text)
                self.assertRegex(text, rf"выпуск останавливают: 1\b.*\n  {cid}: ")
                for runs in ((bad, full), (shaky, bad)):
                    code, new, text = gate(old, *runs)
                    self.assertEqual(code, 0, text)
                    self.assertIn(cid, new["verdict"]["unstable"])
                    self.assertRegex(text, rf"только в одном прогоне из двух.*\n(  .*\n)*  {cid}: ")
                    self.assertEqual(new["schema"]["t"]["required"], ["q"], "отчёт потом станет прошлым")
                    self.assertEqual({p: v for p, v in new["schema"]["t"]["params"].items() if p != "new"}, old["schema"]["t"]["params"])

    def test_broken_schema_differs_between_runs(self) -> None:
        """Совместимой схема не была ни разу: один раз параметра нет, другой раз он обязательный."""
        old = rep("1.0.0")
        one, two = rep("1.1.0"), rep("1.1.0")
        del one["schema"]["t"]["params"]["tz"]
        two["schema"]["t"]["required"].append("tz")
        for runs in ((one, two), (two, one)):
            self.assertEqual(gate(old, *runs)[0], 1)

    def test_passed_then_skipped(self) -> None:
        old, passed, skipped = rep("1.0.0", check("a")), rep("1.1.0", check("a")), rep("1.1.0", check("a", "skip"))
        code, _new, text = gate(old, skipped, skipped)
        self.assertEqual(code, 1, text)
        self.assertIn("  a: проверка раньше проходила, а теперь не выполнилась", text)
        code, new, text = gate(old, skipped, passed)
        self.assertEqual(code, 0, text)
        self.assertEqual([(c["id"], c["status"]) for c in new["checks"] if c.get("flaky")], [("a", "pass")])
        self.assertIn("Нестабильно, прошли только в одном прогоне из двух: 1. a", text)
        self.assertEqual(gate(old, rep("1.1.0", check("a"), check("t.new.coverage", "skip")))[0], 0, "новый параметр без проверки")

    def test_field_lost_once_and_twice(self) -> None:
        old, full, cut, absent = rep("1.0.0"), rep("1.1.0"), rep("1.1.0"), rep("1.1.0")
        cut["answers"]["t {}"]["fields"] = ["rows", "rows[].path"]
        code, new, text = gate(old, cut, full)
        self.assertEqual((code, set(new["verdict"]["unstable"])), (0, {"field.t.rows[].line"}), text)
        self.assertEqual(gate(old, cut, cut)[0], 1)
        absent["schema"], absent["answers"] = {}, {}
        self.assertEqual(gate(old, absent, cut)[0], 1, "единственный ответ инструмента без поля")

    def test_flaky_is_marked_and_not_fixed(self) -> None:
        old = rep("1.0.0", check("a"), check("b", "fail"))
        one, two = rep("1.1.0", check("a", "fail"), check("b", "fail")), rep("1.1.0", check("a"), check("b"))
        report.confirm(one, two)
        self.assertEqual({c["id"] for c in one["checks"] if c.get("flaky")}, {"a", "b"})
        diff = report.compare(one, old)
        self.assertEqual((diff["regressed"], diff["fixed"]), ([], []))

    def test_skip_does_not_excuse(self) -> None:
        one, two = rep("1.1.0", check("a", "fail")), rep("1.1.0", check("a", "skip"))
        report.confirm(one, two)
        self.assertEqual(one["checks"][0]["status"], "fail")

    def test_answer_failed_once_takes_fields_from_second_run(self) -> None:
        for first, second, want in ((None, ["a"], ["a"]), (["a"], ["b"], ["a", "b"]), (None, None, None)):
            one, two = rep("1.1.0"), rep("1.1.0")
            one["answers"]["t {}"]["fields"], two["answers"]["t {}"]["fields"] = first, second
            report.confirm(one, two)
            self.assertEqual(one["answers"]["t {}"]["fields"], want)

    def test_broken_once_takes_checks_from_second_run(self) -> None:
        old = rep("1.0.0", check("a"), check("b"))
        one, two = rep("1.1.0", check("scanner.crash.f.1", **CRASH)), rep("1.1.0", check("a"), check("b"))
        report.confirm(one, two)
        self.assertEqual(scan.stops(one, old, report.compare(one, old), [])[1], {})

    def test_broken_twice_at_different_lines(self) -> None:
        old = rep("1.0.0", check("a"))
        one, two = (rep("1.1.0", check("a"), check(f"scanner.crash.f.{n}", **CRASH)) for n in (1, 2))
        report.confirm(one, two)
        self.assertEqual(set(scan.stops(one, old, report.compare(one, old), [])[1]), {"scanner.crash.f.1"})

    def test_skipped_then_failed(self) -> None:
        """После сбоя шага следующие пропускаются. Шаг, который не прошёл ни в одном прогоне, - сбой."""
        old = rep("1.0.0", check("a"), check("b"))
        one, two = rep("1.1.0", check("a", "fail"), check("b", "skip")), rep("1.1.0", check("a"), check("b", "fail"))
        report.confirm(one, two)
        self.assertEqual(set(scan.stops(one, old, report.compare(one, old), [])[1]), {"b"})

    def test_single_crash_of_own_daemon_stays(self) -> None:
        old = rep("1.0.0", check("a"), check("b"))
        for first, second in ((check("a", "fail", crash=True), check("a")), (check("a"), check("a", "fail", crash=True))):
            one, two = rep("1.1.0", first, check("b", "fail")), rep("1.1.0", second, check("b"))
            report.confirm(one, two)
            self.assertEqual(set(scan.stops(one, old, report.compare(one, old), [])[1]), {"a"})
        known, new = rep("1.0.0", check("a", "fail", crash=True)), rep("1.1.0", check("a", "fail", crash=True))
        self.assertEqual(scan.stops(new, known, report.compare(new, known), []), ([], {}), "падало и раньше")

    def test_failed_only_in_second_run_is_unstable(self) -> None:
        one, two = rep("1.1.0", check("a", "fail"), check("b")), rep("1.1.0", check("a"), check("b", "fail"))
        report.confirm(one, two)
        self.assertEqual([c["id"] for c in one["checks"] if c.get("flaky")], ["a", "b"])

    def test_server_crash_stays(self) -> None:
        old, full, cut = rep("1.0.0", check("a")), rep("1.1.0", check("a")), rep("1.1.0")
        cut["checks"][0]["status"] = "fail"
        report.crashed(full, cut)
        down, why = scan.stops(full, old, report.compare(full, old), [])
        self.assertEqual((down, why), (["server.alive"], {}))

    def test_crash_while_editing_stays(self) -> None:
        old, full, cut = (rep(v, check("server.edits")) for v in ("1.0.0", "1.1.0", "1.1.0"))
        cut["checks"][1]["status"] = "fail"
        report.crashed(full, cut)
        self.assertEqual(scan.stops(full, old, report.compare(full, old), [])[0], ["server.edits"])


    def test_both_versions_crashed(self) -> None:
        """Прошлая версия упала так же: сборка всё равно не проверена, публиковать её нельзя."""
        for cid in report.SERVER:
            old, new = (rep(v, check(cid, "fail")) for v in ("1.0.0", "1.1.0"))
            with self.subTest(cid):
                self.assertIn(cid, scan.stops(new, old, report.compare(new, old), [])[0])

    def test_cut_report_is_noticed(self) -> None:
        self.assertEqual(report.cut(rep("1.0.0", check("a", "fail"), check("scanner.crash.f.1", **CRASH, area="source"))), [])
        for c in (check("server.start", "fail"), check("scanner.crash.f.1", **CRASH)):
            self.assertEqual(report.cut(rep("1.0.0", c)), [c["title"]])


class PreviousRelease(unittest.TestCase):
    def test_failed_start_is_repeated(self) -> None:
        """Прошлая версия один раз не запустилась: без повтора сравнивать было бы не с чем."""
        cut, full = rep("1.0.0", check("server.start", "fail")), rep("1.0.0", check("a"))
        for runs, seconds, want in (([cut, full], 1, full), ([full], 1, full), ([cut], scan.LIMIT, cut)):
            with self.subTest(len(runs)), tempfile.TemporaryDirectory() as tmp, mock.patch.object(scan, "scan", side_effect=runs), \
                    mock.patch.object(scan, "save"), mock.patch.object(release, "get", return_value=(None, None)), \
                    mock.patch("time.monotonic", side_effect=[0, seconds]):
                self.assertIs(scan.by_version("1.0.0", mock.Mock(out=Path(tmp), fresh=False)), want)


class SelfCheck(unittest.TestCase):
    """Сканер не заметил порчу данных или пустую проверку: такому отчёту верить нельзя, чей бы он ни был."""

    IDS = ("scanner.damage", "scanner.effects")

    def blind(self, cid: str, status: str = "fail") -> dict:
        return check(cid, status, cause="scanner-blind", area="source", actual="порча не замечена")

    def test_failed_in_either_version(self) -> None:
        for cid in self.IDS:
            for old, new, want in (("fail", "pass", 3), ("pass", "fail", 3), ("pass", "pass", 0)):
                with self.subTest(cid, old=old, new=new):
                    code, kept, _ = gate(rep("1.0.0", self.blind(cid, old)), *[rep("1.1.0", self.blind(cid, new))] * (2 if new == "fail" else 1))
                    self.assertEqual((code, report.summary(kept, None).count("\nПроверено не всё: ")), (want, 1 if want else 0))

    def test_is_not_a_regression(self) -> None:
        """Не прошла только у новой версии: сравнение неполное, но в программе ничего не отвалилось. Удачный повтор снимает и это."""
        for cid in self.IDS:
            old, bad, good = rep("1.0.0", self.blind(cid, "pass")), rep("1.1.0", self.blind(cid)), rep("1.1.0", self.blind(cid, "pass"))
            with self.subTest(cid):
                code, kept, text = gate(old, bad, bad)
                self.assertEqual((code, report.compare(kept, old)["regressed"]), (3, []), "заголовок карты строится по этому списку")
                self.assertIn("\nПроверено не всё: Не прошла самопроверка сканера: ", text)
                self.assertIn("отвалилось 0, новые сбои 0", text)
                self.assertNotIn("  отвалилось  ", text)
                self.assertEqual(gate(old, bad, good)[0], 0)

    def test_saved_report_is_replaced(self) -> None:
        for cid in self.IDS:
            for again in ([rep("1.0.0", self.blind(cid)), rep("1.0.0", self.blind(cid, "pass"))], [rep("1.0.0", self.blind(cid))] * 2):
                with self.subTest(cid), tempfile.TemporaryDirectory() as tmp, mock.patch.object(scan, "scan", side_effect=again) as run, mock.patch.object(scan, "save"), \
                        mock.patch.object(release, "get", return_value=(None, None)):
                    Path(tmp, "1.0.0").mkdir()
                    Path(tmp, "1.0.0", "report.json").write_text(json.dumps(rep("1.0.0", self.blind(cid))), encoding="utf-8")
                    self.assertIs(scan.by_version("1.0.0", mock.Mock(out=Path(tmp), fresh=False)), again[-1])
                    self.assertEqual(run.call_count, 2)

    def test_reason_is_on_the_map(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            report.html({**rep("1.1.0"), "static": {}, "version_line": "", "platform": "", "date": "", "gaps": ["прошлый выпуск не скачался"]}, None, Path(tmp, "map.html"))
            self.assertIn('"gaps":["прошлый выпуск не скачался"]', Path(tmp, "map.html").read_text(encoding="utf-8"))


class Hung(unittest.TestCase):
    def serve(self, *answers: bytes) -> str:
        """Сервер, который на запрос шлёт эти куски по очереди, последний - без конца."""
        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                self.rfile.read(int(self.headers["Content-Length"]))
                self.send_response(200)
                self.end_headers()
                try:
                    for a in answers:
                        self.wfile.write(a)
                    while answers[-1] == b":\n\n":
                        time.sleep(0.05)
                        self.wfile.write(answers[-1])
                except OSError:
                    pass

            def log_message(self, *a) -> None:
                pass
        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        srv.daemon_threads = True
        self.addCleanup(srv.server_close)
        self.addCleanup(srv.shutdown)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        return f"http://127.0.0.1:{srv.server_address[1]}/"

    def test_keep_alive_is_not_an_answer(self) -> None:
        raw = McpClient(self.serve(b":\n\n"), 0.5).call("t", {})
        self.assertEqual(raw["kind"], "transport")
        self.assertIn("timed out", raw["text"])

    def test_answer_after_keep_alive(self) -> None:
        self.assertEqual(McpClient(self.serve(b":\n\n", b'data: {"id": 1, "result": {"content": [{"text": "{}"}]}}\n\n')).call("t", {})["kind"], "json")

    def test_only_silent_server_is_stopped(self) -> None:
        """Вызовы идут параллельно, поэтому два таймаута подряд бывают и от одной паузы машины."""
        for url, over, killed in ((self.serve(b'{"id": 1, "result": {}}'), False, False), (f"http://127.0.0.1:{free_port()}/", False, True), (self.serve(b'{"id": 1, "result": {}}'), True, True)):
            stand, proc, log = Stand(Path(sys.executable), Path("."), []), mock.Mock(), mock.Mock()
            stand.client, stand.procs = McpClient(url), [(mock.Mock(), mock.Mock()), (proc, log)]
            with self.subTest(url=url, over=over), mock.patch.object(McpClient, "until", 0 if over else float("inf")):
                stand.kill()
                self.assertEqual(proc.kill.called, killed)

    def test_command(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            run = lambda code, t=30: run_cli(Path(sys.executable), ["-c", code], Path(tmp), t)  # noqa: E731
            self.assertEqual(run("raise SystemExit(1)").returncode, 1)
            self.assertRaisesRegex(Down, "зависла", run, "import time; time.sleep(30)", 0.5)
            self.assertRaisesRegex(Down, "упала", run, "import os; os._exit(101)")
            with mock.patch.object(McpClient, "until", 0):
                self.assertRaisesRegex(Down, "время прогона вышло", run, "")

    def test_temporary_server_did_not_start(self) -> None:
        lab = Lab("", [], [])
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(Stand, "start", side_effect=RuntimeError("код 1")):
            index_checks.incremental(lab, Path(sys.executable), Path(tmp) / "incr_poly", "poly")
        self.assertEqual(lab.fallen, ["incr_poly, запуск: RuntimeError: код 1"])

    def test_wrong_key_is_not_a_crash(self) -> None:
        self.assertEqual(subprocess.run([sys.executable, scan.__file__, "--binary", "нет такого"], capture_output=True, timeout=60).returncode, 4)

    def test_dead_server_is_not_called(self) -> None:
        """В Windows каждый отказ в соединении занимает 2 с: после падения прогон шёл бы больше 15 минут."""
        lab = Lab("", [], [])
        lab.dead = lambda: ["serve"]
        with mock.patch.object(McpClient, "connect") as connect:
            self.assertEqual(lab.call("t", {}).kind, "transport")
        connect.assert_not_called()

    def test_slow_answers_do_not_outlive_the_run(self) -> None:
        """Каждый ответ быстрее секунды, но прогон уже вышел за предел: сервер останавливаем, а не ждём дальше."""
        lab, killed = Lab("", [], []), []
        lab.hung, lab.dead = lambda: killed.append("serve"), lambda: killed
        with mock.patch.object(McpClient, "until", 0), mock.patch.object(McpClient, "connect") as connect:
            kinds = [lab.call("t", {"n": n}).kind for n in range(3)]
        self.assertEqual((kinds, killed), (["transport"] * 3, ["serve"]))
        connect.assert_not_called()

    def test_two_timeouts_in_a_row(self) -> None:
        good = {"ok": True, "kind": "json", "data": {}, "text": "{}"}
        for replies, want in (([TimeoutError("timed out"), good, TimeoutError("timed out")], 0), ([TimeoutError("timed out")] * 3, 1), ([ConnectionRefusedError()] * 3, 0)):
            lab = Lab("", [], [])
            lab.hung = mock.Mock()
            with self.subTest(replies), mock.patch("cimap.lab.McpClient", until=float("inf")) as client:
                client.return_value.call.side_effect = replies
                for n in range(3):
                    lab.call("t", {"n": n})
                self.assertEqual(lab.hung.call_count, want)


class Isolation(unittest.TestCase):
    def test_settings_of_the_machine_do_not_reach_the_server(self) -> None:
        with mock.patch.dict("os.environ", {"CODE_INDEX_HOME": "свой", "GIT_CONFIG_GLOBAL": "свой", "GIT_CONFIG_COUNT": "1", "GIT_DIR": "свой"}):
            env = Stand(Path(sys.executable), Path("стенд"), []).env
        self.assertEqual({k: v for k, v in env.items() if k.startswith(("CODE_INDEX_H", "GIT_"))},
                         {"CODE_INDEX_HOME": str(Path("стенд/home")), "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_SYSTEM": os.devnull})


    @unittest.skipUnless(shutil.which("git"), "нужен git")
    def test_reference_repositories_are_on_their_own(self) -> None:
        """git rebase -x передаёт GIT_DIR, а attributes и ignore лежат в домашней папке: ни то ни другое не трогает эталон."""
        def git(root: Path, *args: str) -> str:
            return subprocess.run(["git", "-C", str(root), *args], env=fixtures.git_env(), check=True, capture_output=True, text=True, encoding="utf-8").stdout

        with tempfile.TemporaryDirectory() as tmp:
            mine, home = Path(tmp, "mine"), Path(tmp, "home")
            (home / "git").mkdir(parents=True)
            for name, text in (("attributes", "* -diff\n"), ("ignore", "*.py\n*.bsl\n")):
                (home / "git" / name).write_text(text, encoding="utf-8")
            mine.mkdir()
            git(mine, "init", "-q", "-b", "main")
            before = {p.name: p.read_bytes() for p in (mine / ".git").iterdir() if p.is_file()}
            with mock.patch.dict("os.environ", {"GIT_DIR": str(mine / ".git"), "GIT_WORK_TREE": str(mine), "XDG_CONFIG_HOME": str(home)}):
                for make, commits, file in ((fixtures.make_git_repo, 4, "app/main.py"), (fixtures.make_git_bsl, 2, "CommonModules/РаботаСЗаказами/Ext/Module.bsl")):
                    root = Path(tmp, make.__name__)
                    make(root)
                    self.assertEqual(git(root, "rev-list", "--count", "HEAD").strip(), str(commits))
                    self.assertIn("+", git(root, "log", "-p", "--format=", "--", file))
                    self.assertNotIn("Binary files", git(root, "log", "-p", "--format=", "--", file))
            self.assertEqual({p.name: p.read_bytes() for p in (mine / ".git").iterdir() if p.is_file()}, before)
            self.assertEqual(git(mine, "for-each-ref"), "")


class Reason(unittest.TestCase):
    def test_end_of_log_is_kept(self) -> None:
        lab = Lab("", [], [])
        lab.add("server.alive", "Сервер жив", False, cause="server-down", actual="упали: ['serve']\n" + "INFO\n" * 900 + "stack overflow")
        text = lab.checks[0]["actual"]
        self.assertTrue(text.startswith("упали: ['serve']") and text.endswith("stack overflow") and len(text) <= 1800)


class Summary(unittest.TestCase):
    def test_names_every_reason(self) -> None:
        old, new = rep("1.0.0", check("a", tool="t"), check("b"), check("c")), rep("1.1.0", check("a", "fail", tool="t"), check("c", flaky=True))
        diff = report.compare(new, old)
        scan.stops(new, old, diff, [{"id": "b", "baseline": "1.0.0", "reason": "убрана"}])
        text = report.summary(new, diff)
        for part in ("отвалилось  t: 1", "Принято намеренно  b: убрана", "Нестабильно, прошли только в одном прогоне из двух: 1. c"):
            self.assertIn(part, text)
        scan.stops(new, old, diff, [])
        self.assertIn("  b: проверка раньше проходила", report.summary(new, diff))


class Whole(unittest.TestCase):
    """Ответ сверяется целиком: число строк совпасть может и у неверного ответа."""

    ROWS = [{"name": "Склад", "line": 3}, {"name": "Товар", "line": 7}]

    def test_rows(self) -> None:
        first, second = self.ROWS
        self.assertEqual(truth.gaps([second, first], self.ROWS), [])
        for bad in ([first], [first, second, second], [first, {**second, "line": 8}], [first, {"line": 7}], [first, second, "Склад"], {}, None, "не то"):
            self.assertTrue(truth.gaps(bad, self.ROWS), bad)

    def test_order_matters_in_a_path(self) -> None:
        self.assertEqual(truth.gaps(self.ROWS, tuple(self.ROWS)), [])
        self.assertTrue(truth.gaps(self.ROWS[::-1], tuple(self.ROWS)))

    def test_new_field_is_not_an_error(self) -> None:
        self.assertEqual(truth.gaps([{**x, "column": 1} for x in self.ROWS], self.ROWS), [])

    def test_truth_is_read_from_the_code(self) -> None:
        cfg, tricky = truth.Code(fixtures.bsl_cfg_files()), truth.Code(fixtures.tricky_files())
        self.assertEqual([(c.caller, c.callee, c.line) for c in cfg.chain("ОбработкаПроведения", "ОкруглитьСумму")],
                         [("ОбработкаПроведения", "РаботаСЗаказами.ОбработатьЗаказ", 2), ("ОбработатьЗаказ", "РассчитатьСумму", 13), ("РассчитатьСумму", "ОкруглитьСумму", 4)])
        self.assertEqual([(c.callee, c.stack) for c in tricky.calls if c.caller == "ОбойтиСтроки"],
                         [("ОбщегоНазначения.СообщитьПользователю", ("loop", "try", "if")), ("ВнутриПопытки", ("loop", "try", "if")), ("ВИсключении", ("loop", "try")), ("ВПока", ("loop",)), ("ПослеЦикла", ())])
        self.assertNotIn("ФиктивныйВызов", [c.callee for c in tricky.calls])
        self.assertEqual([x[1:] for x in truth.link_path("Document.ЗаказКлиента", "Catalog.Договоры")],
                         [("Document.ЗаказКлиента", "Контрагент", "Catalog.Контрагенты"), ("Catalog.Контрагенты", "ОсновнойДоговор", "Catalog.Договоры")])

    def test_wrong_answer_passes_nowhere(self) -> None:
        for body in ("не то", {"result": []}, {"result": {}}, {"result": [{}]}):
            lab = Lab("", [], [])
            lab.schema = dict.fromkeys(BASE, {"inputSchema": {}})
            with tempfile.TemporaryDirectory() as tmp, mock.patch.object(Lab, "call", lambda self, tool, args: Answer(tool, args, {"ok": True, "kind": "json", "data": body, "text": ""})):
                fixtures.make_git_repo(Path(tmp) / "git")
                whole.run(lab, Path(tmp))
            self.assertGreater(len(lab.checks), 50)
            self.assertEqual([c["id"] for c in lab.checks if c["status"] != "fail"], [], body)


    def test_counts_agree_with_lists(self) -> None:
        fine = ({"items": [1, 2], "items_total": 2, "items_count": 2}, {"items": [1], "items_total": 3, "items_has_more": True, "items_offset": 1, "items_shown": 1},
                {"items": [], "items_total": 3, "items_offset": 9}, {"items": [1], "items_total": 3, "truncated": True}, {"items": [1], "items_total": 3, "items_listed": False},
                {"items": [1], "items_count": 1, "items_has_more": True}, {"items_total": 3}, {"items": None, "items_total": 3},
                {"items": [0] * 10, "items_total": 12}, {"data_sets": [{"items": [{}, {}]}], "data_sets_count": 3}, {"data_sets": [{}], "data_sets_count": 1})
        wrong = ({"items": [1, 2], "items_total": 1}, {"items": [1, 2], "items_total": 3}, {"items": [], "items_total": 1}, {"items": [1], "items_shown": 2, "items_total": 1},
                 {"items": [1], "items_total": 1, "items_has_more": True}, {"items": [1], "items_total": 1, "items_offset": 1}, {"items": [1], "items_total": 0, "truncated": True},
                 {"data_sets": [{}], "data_sets_count": 0}, {"data_sets": [{}], "data_sets_count": 2}, {"data_sets": [{"items": [{}, {}]}], "data_sets_count": 1}, {"data_sets": [{"items": [{}, {}]}], "data_sets_count": 4})
        for o in fine:
            with self.subTest(o):
                self.assertEqual(whole.miscounted({"result": [o]}), [])
        for o in wrong:
            with self.subTest(o):
                self.assertEqual(len(whole.miscounted({"result": [o]})), 1)


class Helpers(unittest.TestCase):
    def test_fields(self) -> None:
        self.assertEqual(fields({"files": {"src/a.py": ["1: x"]}, "rows": [{"a": 1}, {"b": {"c": None}}]}),
                         {"files", "files.*", "rows", "rows[].a", "rows[].b", "rows[].b.c"})

    def test_network_failure_is_unavailable(self) -> None:
        for exc in (OSError("нет сети"), http.client.IncompleteRead(b"")):
            with self.subTest(exc), mock.patch("urllib.request.urlopen", side_effect=exc), mock.patch("time.sleep"):
                self.assertRaises(release.Unavailable, release.fetch, "https://example.invalid/")

    def test_download_is_checked(self) -> None:
        """Программа чужой сборки не распаковывается и не запускается, а токен уходит только в API."""
        name, blob = release.asset(), b"archive"
        good = "sha256:" + hashlib.sha256(blob).hexdigest()
        cases = ([{"name": name, "digest": good}], [{"name": name, "digest": "sha256:0"}], [{"name": name, "digest": None}], [{"name": "другой", "digest": good}], [], None, [None], 5)
        for assets in (*cases, "не запись"):
            asked = []

            def opened(request: urllib.request.Request, timeout: int) -> io.BytesIO:
                asked.append((request.full_url, request.unredirected_hdrs.get("Authorization"), request.headers.get("Authorization")))
                return io.BytesIO(json.dumps([] if assets == "не запись" else {"assets": assets}).encode() if request.full_url.startswith(release.API) else blob)

            with self.subTest(assets), tempfile.TemporaryDirectory() as tmp, mock.patch("urllib.request.urlopen", side_effect=opened), \
                    mock.patch.object(release, "TOKEN", "t"), mock.patch.object(release, "unpack") as unpack, contextlib.redirect_stdout(io.StringIO()):
                self.assertRaises(release.Unavailable, release.get, "1.0.0", Path(tmp))  # в «архиве» нет программы, поэтому исключение есть всегда
                self.assertEqual([c.args[0] for c in unpack.call_args_list], [blob, blob] if assets is cases[0] else [], "программа и исходники")
                self.assertEqual([bool(token) for _, token, _ in asked], [True, False, False][:len(asked)])
                self.assertEqual([again for _, _, again in asked], [None] * len(asked), "этот заголовок ушёл бы и при перенаправлении")

    def test_cached_program_is_checked(self) -> None:
        """Подменённая в кэше программа и отметка прежнего сканера: скачать заново."""
        exe = "bsl-indexer.exe" if release.asset().endswith(".zip") else "bsl-indexer"

        def unpack(blob: bytes, name: str, dest: Path) -> None:
            if dest.name == "bin":
                (dest / exe).write_bytes(b"good")
            else:
                (dest / "code-index-mcp-1.0.0/crates").mkdir(parents=True)

        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(release, "verified", return_value=b"") as verified, mock.patch.object(release, "fetch", return_value=b""), \
                mock.patch.object(release, "unpack", side_effect=unpack), contextlib.redirect_stdout(io.StringIO()):
            program, mark = Path(tmp) / "v1.0.0/bin" / exe, Path(tmp) / "v1.0.0/bin/.ok"
            for spoil, downloads in ((lambda: None, 1), (lambda: None, 1), (lambda: program.write_bytes(b"bad"), 2), (lambda: mark.write_text("ok"), 3), (lambda: mark.write_bytes(b"\xff\xfe"), 4), (program.unlink, 5)):
                if downloads > 1 or mark.exists():
                    spoil()
                self.assertEqual(release.get("1.0.0", Path(tmp))[0].read_bytes(), b"good")
                self.assertEqual(verified.call_count, downloads)

    def test_branch_build_is_compared_with_the_latest_release(self) -> None:
        """Ветка носит номер вышедшего выпуска, пока его не подняли: сравнивать надо с ним. Выпуск сравнивается с предыдущим, и при повторе задачи тоже."""
        def head(url: str, method: str = "GET") -> bytes:
            if "/v1.3.0/" in url:  # метка есть, архивов ещё нет: выпуск собирается
                raise urllib.error.HTTPError(url, 404, "", None, None)
            return b""

        with mock.patch.object(release, "versions", return_value=["1.1.0", "1.2.0", "1.3.0"]), mock.patch.object(release, "fetch", side_effect=head):
            for binary, publish, number, want in ((True, False, "1.2.0", "1.2.0"), (True, False, "1.3.0", "1.2.0"), (True, False, "", "1.2.0"), (True, False, "1.1.5", "1.1.0"),
                                                  (True, True, "1.2.0", "1.1.0"), (True, True, "1.3.0", "1.2.0"), (False, False, "1.2.0", "1.1.0")):
                args = argparse.Namespace(baseline=None, binary=Path("x") if binary else None, publish=publish)
                with self.subTest(binary=binary, publish=publish, number=number), mock.patch.object(scan, "by_version", side_effect=lambda v, _: {"version": v}):
                    self.assertEqual(scan.previous(args, number)["version"], want)

    def test_taken_port_is_replaced(self) -> None:
        """Порт заняли между выбором и запуском serve: это не сбой сервера, нужен другой порт."""
        serve = ("import socket, sys, time\ntry:\n    s = socket.create_server(('127.0.0.1', int(sys.argv[1])))\n"
                 "except OSError as e:\n    sys.exit(f'os error {getattr(e, \"winerror\", None) or e.errno}')\ntime.sleep(60)")

        def spawn(stand: Stand, args: list, log: str) -> subprocess.Popen:
            if args[0] == "daemon":
                (stand.home / "daemon.json").write_text("{}", encoding="utf-8")
            port = args[args.index("--port") + 1] if "--port" in args else "0"
            handle = (stand.ws / log).open("ab")
            stand.procs.append((subprocess.Popen([sys.executable, "-c", serve, port], stdout=handle, stderr=handle), handle))
            return stand.procs[-1][0]

        with tempfile.TemporaryDirectory() as tmp, socket.create_server(("127.0.0.1", 0)) as other:
            taken, free = other.getsockname()[1], free_port()
            stand = Stand(Path(sys.executable), Path(tmp), [{"alias": "a", "path": Path(tmp), "language": "python"}])
            with mock.patch.object(Stand, "_spawn", spawn), mock.patch("cimap.server.McpClient"), \
                    mock.patch("cimap.server.free_port", side_effect=[taken, free]), \
                    mock.patch.object(Stand, "states", lambda s: {"a": "ready"} if s.port == free else {}):
                try:
                    self.assertEqual(stand.start(20).port, free)
                finally:
                    stand.stop()


if __name__ == "__main__":
    unittest.main()
