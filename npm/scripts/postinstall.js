#!/usr/bin/env node
// postinstall: скачивает архив с готовым бинарником code-index из GitHub
// Releases под текущую платформу и распаковывает его системным `tar`.
//
// Архивы уже публикуются в каждом релизе (.github/workflows/release.yml),
// отдельные сырые бинарники не нужны.
//
// Перед распаковкой архив сверяется с суммой SHA-256, которую
// publish-registry.yml закрепляет в package.json при публикации (поле
// archiveSha256). Суммы нет или она не совпала — установка прерывается,
// способа отключить сверку нет.
//
// `tar` есть из коробки: Windows 10 1803+ (bsdtar понимает и .zip, и .tar.gz),
// все Linux/macOS. Сеть нужна только при установке. Нет сборки под платформу
// или нет tar — печатаем понятное сообщение и выходим с кодом 1.

'use strict';

const crypto = require('crypto');
const fs = require('fs');
const os = require('os');
const path = require('path');
const https = require('https');
const { execFileSync } = require('child_process');

const REPO = 'Regsorm/code-index-mcp';

// platform-arch -> { archive: имя архива в релизе, bin: имя бинарника внутри }
const TARGETS = {
  'win32-x64': { archive: 'code-index-windows-x64.zip', bin: 'code-index.exe' },
  'linux-x64': { archive: 'code-index-linux-x64.tar.gz', bin: 'code-index' },
  'darwin-arm64': { archive: 'code-index-macos-arm64.tar.gz', bin: 'code-index' },
};

const SHA256_HEX = /^[0-9a-f]{64}$/i;

// Ожидаемая сумма архива из package.json (поле archiveSha256).
function expectedSha256(pkg, archive) {
  const sums = pkg && pkg.archiveSha256;
  const value = sums && Object.prototype.hasOwnProperty.call(sums, archive)
    ? sums[archive]
    : undefined;
  if (typeof value !== 'string' || !SHA256_HEX.test(value)) {
    throw new Error(
      `В пакете нет закреплённой суммы SHA-256 для ${archive}: проверить скачанный архив нечем`
    );
  }
  return value.toLowerCase();
}

function sha256File(filePath) {
  return crypto.createHash('sha256').update(fs.readFileSync(filePath)).digest('hex');
}

// Сверка суммы до распаковки. extract вызывается только при совпадении,
// архив удаляется в любом случае.
function verifyThenExtract(archivePath, expected, extract) {
  try {
    if (typeof expected !== 'string' || !SHA256_HEX.test(expected)) {
      throw new Error('Не задана ожидаемая сумма SHA-256 архива');
    }
    const actual = sha256File(archivePath);
    if (actual !== expected.toLowerCase()) {
      throw new Error(
        `Сумма SHA-256 скачанного архива не совпала с закреплённой в пакете: ` +
        `ожидалась ${expected.toLowerCase()}, получена ${actual}`
      );
    }
    extract();
  } finally {
    try { fs.unlinkSync(archivePath); } catch (_) { /* не критично */ }
  }
}

// Скачивание с поддержкой редиректов (GitHub Releases отдаёт 302 на CDN).
function download(currentUrl, redirectsLeft, archivePath, cb) {
  if (redirectsLeft < 0) {
    return cb(new Error('Слишком много редиректов'));
  }
  https
    .get(currentUrl, { headers: { 'User-Agent': 'code-index-mcp-postinstall' } }, (res) => {
      const { statusCode } = res;
      if ([301, 302, 307, 308].includes(statusCode) && res.headers.location) {
        res.resume();
        return download(res.headers.location, redirectsLeft - 1, archivePath, cb);
      }
      if (statusCode !== 200) {
        res.resume();
        return cb(new Error(`HTTP ${statusCode} для ${currentUrl}`));
      }
      const file = fs.createWriteStream(archivePath);
      res.pipe(file);
      file.on('finish', () => file.close(() => cb(null)));
      file.on('error', (err) => cb(err));
    })
    .on('error', (err) => cb(err));
}

function main() {
  const pkg = require('../package.json');
  const { version } = pkg;
  const key = `${process.platform}-${process.arch}`;
  const target = TARGETS[key];

  if (!target) {
    console.error(
      `[code-index-mcp] Нет готового бинарника для платформы "${key}".\n` +
      `Поддерживаются: ${Object.keys(TARGETS).join(', ')}.\n` +
      `Соберите из исходников: https://github.com/${REPO}`
    );
    process.exit(1);
  }

  // Сумму берём до скачивания: без неё качать бессмысленно.
  let expected;
  try {
    expected = expectedSha256(pkg, target.archive);
  } catch (e) {
    console.error(`[code-index-mcp] ${e.message}. Установка прервана.`);
    process.exit(1);
  }

  const url = `https://github.com/${REPO}/releases/download/v${version}/${target.archive}`;
  const binDir = path.join(__dirname, '..', 'bin');
  // Архив качаем прямо в binDir, чтобы распаковывать tar-ом по относительному
  // имени (cwd = binDir) — путь с двоеточием диска tar трактует как remote-хост.
  const archivePath = path.join(binDir, target.archive);

  fs.mkdirSync(binDir, { recursive: true });

  download(url, 5, archivePath, (err) => {
    if (err) {
      console.error(
        `[code-index-mcp] Не удалось скачать архив (${target.archive} v${version}): ${err.message}\n` +
        `URL: ${url}`
      );
      process.exit(1);
    }

    // Распаковка системным tar по относительному имени в cwd=binDir.
    // На Windows зовём системный bsdtar явно (System32\tar.exe) — он понимает
    // .zip; полагаться на первый `tar` из PATH нельзя (там может оказаться GNU
    // tar, который .zip не читает и трактует диск C: как remote-хост).
    const tarCmd = process.platform === 'win32'
      ? path.join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'tar.exe')
      : 'tar';
    try {
      verifyThenExtract(archivePath, expected, () => {
        try {
          execFileSync(tarCmd, ['-xf', target.archive], { cwd: binDir, stdio: 'inherit' });
        } catch (e) {
          throw new Error(
            `Не удалось распаковать архив через tar: ${e.message}\n` +
            `Убедитесь, что в системе есть tar (Windows 10 1803+, Linux, macOS).\n` +
            `Архив: ${archivePath}`
          );
        }
      });
    } catch (e) {
      console.error(`[code-index-mcp] ${e.message}`);
      process.exit(1);
    }

    const dest = path.join(binDir, target.bin);
    if (!fs.existsSync(dest)) {
      console.error(
        `[code-index-mcp] После распаковки не найден бинарник "${target.bin}" в ${binDir}.`
      );
      process.exit(1);
    }
    if (process.platform !== 'win32') {
      fs.chmodSync(dest, 0o755);
    }
    console.log(`[code-index-mcp] Бинарник установлен: ${dest}`);
  });
}

if (require.main === module) {
  main();
}

module.exports = { TARGETS, expectedSha256, sha256File, verifyThenExtract };
