#!/usr/bin/env node
// Закрепляет суммы SHA-256 архивов выпуска в npm/package.json (поле
// archiveSha256), с которыми postinstall.js сверяет скачанный архив.
// Запускается из .github/workflows/publish-registry.yml перед npm publish;
// в пакет не входит (его нет в "files").
//
//   node pin-checksums.js [--wait-digest] <release.json> <package.json>
//
// release.json — ответ GitHub API GET /repos/{owner}/{repo}/releases/tags/{tag}:
// у каждого файла выпуска есть поле digest вида "sha256:<hex>".
// Коды выхода: 0 — суммы записаны; 3 — архивы ещё выкладываются, имеет смысл
// подождать; 1 — ошибка, ждать бесполезно (нет суммы, чужой выпуск, плохие входы).
// С --wait-digest архив, уже выложенный (state=uploaded), но без заполненного
// digest, даёт 4: GitHub дописывает сумму с задержкой, и CI ждёт её
// ограниченное время. Без флага это по-прежнему ошибка 1; испорченный digest —
// ошибка 1 всегда.

'use strict';

const fs = require('fs');
const { TARGETS } = require('./postinstall');

const EXIT_NOT_READY = 3;
const EXIT_DIGEST_PENDING = 4;

class NotReadyError extends Error {}
// Архив выложен, а поле digest пустое: суммы нет, но она может появиться.
class DigestPendingError extends Error {}

// Возвращает копию package.json с полем archiveSha256 для всех архивов TARGETS.
function pinChecksums(release, pkg) {
  const tag = release && release.tag_name;
  if (!pkg || typeof pkg.version !== 'string' || tag !== `v${pkg.version}`) {
    throw new Error(
      `Сведения выпуска относятся к ${tag}, а пакет — к версии ${pkg && pkg.version}`
    );
  }
  const assets = Array.isArray(release.assets) ? release.assets : [];
  const sums = {};
  for (const { archive } of Object.values(TARGETS)) {
    const asset = assets.find((a) => a && a.name === archive);
    if (!asset || asset.state !== 'uploaded') {
      throw new NotReadyError(`В выпуске ${tag} ещё нет загруженного архива ${archive}`);
    }
    const m = typeof asset.digest === 'string'
      ? /^sha256:([0-9a-f]{64})$/i.exec(asset.digest)
      : null;
    if (!m) {
      const message =
        `У архива ${archive} в выпуске ${tag} нет суммы SHA-256 (digest: ${JSON.stringify(asset.digest)})`;
      const empty = asset.digest === undefined || asset.digest === null || asset.digest === '';
      throw empty ? new DigestPendingError(message) : new Error(message);
    }
    sums[archive] = m[1].toLowerCase();
  }
  return { ...pkg, archiveSha256: sums };
}

function main(argv) {
  const waitDigest = argv[0] === '--wait-digest';
  const [releasePath, pkgPath, extra] = waitDigest ? argv.slice(1) : argv;
  if (!releasePath || !pkgPath || extra !== undefined) {
    console.error('Использование: node pin-checksums.js [--wait-digest] <release.json> <package.json>');
    return 1;
  }
  let pinned;
  try {
    const release = JSON.parse(fs.readFileSync(releasePath, 'utf8'));
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
    pinned = pinChecksums(release, pkg);
  } catch (e) {
    console.error(e.message);
    if (e instanceof NotReadyError) return EXIT_NOT_READY;
    if (waitDigest && e instanceof DigestPendingError) return EXIT_DIGEST_PENDING;
    return 1;
  }
  fs.writeFileSync(pkgPath, `${JSON.stringify(pinned, null, 2)}\n`);
  for (const [archive, sum] of Object.entries(pinned.archiveSha256)) {
    console.log(`${sum}  ${archive}`);
  }
  return 0;
}

if (require.main === module) {
  process.exitCode = main(process.argv.slice(2));
}

module.exports = {
  EXIT_NOT_READY,
  EXIT_DIGEST_PENDING,
  NotReadyError,
  DigestPendingError,
  pinChecksums,
  main,
};
