"""Получение выпуска: программа bsl-indexer и исходники нужной версии. Токен GitHub не обязателен."""

from __future__ import annotations

import hashlib
import http.client
import io
import json
import os
import platform
import re
import shutil
import stat
import subprocess
import tarfile
import time
import urllib.error
import urllib.request
import zipfile
import zlib
from pathlib import Path

REPO = "https://github.com/Regsorm/code-index-mcp"
API = REPO.replace("github.com", "api.github.com/repos")
TOKEN = os.environ.pop("GITHUB_TOKEN", "")  # только для лимита запросов к API; проверяемая программа его не увидит


class Unavailable(Exception):
    """Выпуск не получить: сеть, GitHub или нет архива. Сама проверка при этом исправна."""


def fetch(url: str, method: str = "GET") -> bytes:
    """Скачать с тремя попытками: сеть раннера иногда подводит. 404 отдаётся как есть, остальное - Unavailable."""
    for attempt in range(3):
        try:
            request = urllib.request.Request(url, headers={"User-Agent": "code-index-map"}, method=method)
            if TOKEN and url.startswith(API + "/"):
                request.add_unredirected_header("Authorization", f"Bearer {TOKEN}")  # при перенаправлении на другой хост не уйдёт
            with urllib.request.urlopen(request, timeout=180) as r:
                return r.read() if method == "GET" else b""
        except (OSError, http.client.HTTPException) as exc:
            if getattr(exc, "code", None) == 404:
                raise
            if attempt == 2:
                raise Unavailable(f"Не удалось скачать {url}: {exc}") from exc
            time.sleep(5)
    return b""


def versions() -> list[str]:
    """Все выпуски по возрастанию, из списка меток git."""
    text = fetch(f"{REPO}.git/info/refs?service=git-upload-pack").decode("utf-8", "replace")
    found = set(re.findall(r"refs/tags/v(\d+\.\d+\.\d+)(?=[\n^])", text))
    return sorted(found, key=vkey)


def vkey(v: str) -> tuple[int, ...]:
    return tuple(int(x) for x in re.findall(r"\d+", v)[:3])


def latest(before: str | None = None, same: bool = False) -> str:
    """Последняя версия раньше before, у которой есть архивы: метка остановленного выпуска их не имеет.

    same - подходит и сама before: сборка ветки носит номер прошлого выпуска, пока его не подняли."""
    for v in reversed(versions()):
        if before is None or vkey(v) < vkey(before) or same and vkey(v) == vkey(before):
            try:
                fetch(f"{REPO}/releases/download/v{v}/{asset()}", "HEAD")
                return v
            except urllib.error.HTTPError:  # 404: у этой метки нет архива
                continue
    return ""


def asset() -> str:
    system, arch = platform.system(), platform.machine().lower()
    if system == "Windows":
        return "bsl-indexer-windows-x64.zip"
    if system == "Darwin" and arch in ("arm64", "aarch64"):
        return "bsl-indexer-macos-arm64.tar.gz"
    if system == "Linux" and arch in ("x86_64", "amd64"):
        return "bsl-indexer-linux-x64.tar.gz"
    raise Unavailable(f"Для {system} {arch} нет готовой сборки. Соберите bsl-indexer сами и укажите --binary и --source.")


def verified(version: str, name: str) -> bytes:
    """Архив программы, чья SHA-256 совпала с той, что GitHub посчитал при загрузке файла в выпуск."""
    answer = json.loads(fetch(f"{API}/releases/tags/v{version}"))
    assets = answer.get("assets") if isinstance(answer, dict) else None
    want = next((a.get("digest") or "" for a in (assets if isinstance(assets, list) else []) if isinstance(a, dict) and a.get("name") == name), None)
    if not want:
        raise Unavailable(f"В выпуске v{version} " + (f"у {name} нет контрольной суммы" if want == "" else f"нет {name}") + ". Программа не запускалась.")
    blob = fetch(f"{REPO}/releases/download/v{version}/{name}")
    got = "sha256:" + hashlib.sha256(blob).hexdigest()
    if got != want:
        raise Unavailable(f"Контрольная сумма {name} выпуска v{version} не совпала: {got}, в выпуске {want}. Программа не запускалась.")
    return blob


def unpack(blob: bytes, name: str, dest: Path) -> None:
    """Распаковка с проверкой путей: архив не должен писать за пределы dest."""
    root = dest.resolve()
    if name.endswith(".zip"):
        with zipfile.ZipFile(io.BytesIO(blob)) as z:
            for n in z.namelist():
                if not (dest / n).resolve().is_relative_to(root):
                    raise RuntimeError(f"подозрительный путь в архиве: {n}")
            z.extractall(dest)
        return
    with tarfile.open(fileobj=io.BytesIO(blob), mode="r:gz") as t:
        for m in t.getmembers():
            if not (dest / m.name).resolve().is_relative_to(root):
                raise RuntimeError(f"подозрительный путь в архиве: {m.name}")
            if m.isfile() or m.isdir():
                m.mode = 0o755 if m.isdir() or m.mode & 0o100 else 0o644
                t.extract(m, dest, set_attrs=True)


def program(folder: Path, exe: str) -> Path | None:
    """Программа из кэша, если она та самая, что была в сверенном архиве."""
    binary, mark = next(iter(sorted(folder.rglob(exe))), None), folder / ".ok"
    return binary if binary and mark.is_file() and mark.read_bytes() == hashlib.sha256(binary.read_bytes()).hexdigest().encode() else None


def get(version: str, cache: Path) -> tuple[Path, Path]:
    """(программа, папка исходников) версии; второй раз берётся из cache."""
    base = cache / f"v{version}"
    name = asset()
    exe = "bsl-indexer.exe" if name.endswith(".zip") else "bsl-indexer"
    for part, url, arc in (("bin", f"{REPO}/releases/download/v{version}/{name}", name),
                           ("src", REPO.replace("github.com", "codeload.github.com") + f"/tar.gz/refs/tags/v{version}", "src.tar.gz")):
        if program(base / part, exe) if part == "bin" else (base / part / ".ok").is_file():
            continue
        print(f"  скачиваю {url}")
        shutil.rmtree(base / part, ignore_errors=True)
        (base / part).mkdir(parents=True)
        try:
            unpack(verified(version, name) if part == "bin" else fetch(url), arc, base / part)
        except (OSError, EOFError, ValueError, KeyError, tarfile.TarError, zipfile.BadZipFile, zlib.error) as exc:
            shutil.rmtree(base / part, ignore_errors=True)
            raise Unavailable(f"Не удалось скачать {url}: {exc}") from exc
        found = next(iter(sorted((base / part).rglob(exe))), None) if part == "bin" else None
        (base / part / ".ok").write_text(hashlib.sha256(found.read_bytes()).hexdigest() if found else "ok", encoding="utf-8")
    binary = program(base / "bin", exe)
    source = next((p.parent for p in sorted((base / "src").glob("*/crates"))), None)
    if not binary or not source:
        raise Unavailable(f"В выпуске {version} нет {exe} или папки crates. Удалите {base} и повторите.")
    if os.name != "nt":
        binary.chmod(binary.stat().st_mode | stat.S_IXUSR)
    return binary, source


def binary_version(binary: Path) -> str:
    try:
        r = subprocess.run([str(binary), "--version"], capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30, stdin=subprocess.DEVNULL)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return f"программа не запускается: {exc}"  # дальше это станет сбоем server.start, код возврата 2
    return (r.stdout or r.stderr).strip()
