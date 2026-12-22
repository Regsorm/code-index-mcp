'use strict';
// Изолированные тесты сверки SHA-256 архивов npm-обёртки: без сети и без
// публикации. Фиктивные архивы создаются во временной папке.
//
//   node --test npm/test/integrity.test.js

const test = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('crypto');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { execFileSync, spawnSync } = require('child_process');

const SCRIPTS = path.join(__dirname, '..', 'scripts');
const { TARGETS, expectedSha256, verifyThenExtract } = require('../scripts/postinstall');
const {
  EXIT_NOT_READY,
  EXIT_DIGEST_PENDING,
  NotReadyError,
  DigestPendingError,
  pinChecksums,
  main: pinMain,
} = require('../scripts/pin-checksums');

const STUB = path.join(__dirname, 'fixtures', 'offline-https.js');
const ARCHIVES = Object.values(TARGETS).map((t) => t.archive);

function tempDir() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'code-index-npm-test-'));
}

function sha256(data) {
  return crypto.createHash('sha256').update(data).digest('hex');
}

function fakeArchive(dir, content = 'fake archive') {
  const file = path.join(dir, 'fake.bin');
  fs.writeFileSync(file, content);
  return { file, sum: sha256(content) };
}

// --- verifyThenExtract -------------------------------------------------------

test('верная сумма: распаковка вызвана, архив удалён', () => {
  const dir = tempDir();
  const { file, sum } = fakeArchive(dir);
  let extracted = 0;
  verifyThenExtract(file, sum.toUpperCase(), () => { extracted += 1; });
  assert.equal(extracted, 1);
  assert.equal(fs.existsSync(file), false);
});

test('несовпадение суммы: отказ, распаковки нет, архив удалён', () => {
  const dir = tempDir();
  const { file, sum } = fakeArchive(dir);
  const wrong = sum.replace(/^./, (c) => (c === '0' ? '1' : '0'));
  let extracted = 0;
  assert.throws(() => verifyThenExtract(file, wrong, () => { extracted += 1; }), /не совпала/);
  assert.equal(extracted, 0);
  assert.equal(fs.existsSync(file), false);
});

test('суммы нет: отказ, распаковки нет, архив удалён', () => {
  for (const missing of [undefined, null, '', 'abc', 'g'.repeat(64)]) {
    const dir = tempDir();
    const { file } = fakeArchive(dir);
    let extracted = 0;
    assert.throws(() => verifyThenExtract(file, missing, () => { extracted += 1; }));
    assert.equal(extracted, 0, `распаковка при сумме ${JSON.stringify(missing)}`);
    assert.equal(fs.existsSync(file), false);
  }
});

// --- expectedSha256 ----------------------------------------------------------

test('сумма из package.json: верная, отсутствующая и испорченная', () => {
  const archive = ARCHIVES[0];
  const sum = 'A'.repeat(64);
  assert.equal(expectedSha256({ archiveSha256: { [archive]: sum } }, archive), sum.toLowerCase());
  assert.throws(() => expectedSha256({}, archive), /нет закреплённой суммы/);
  assert.throws(() => expectedSha256({ archiveSha256: {} }, archive), /нет закреплённой суммы/);
  assert.throws(() => expectedSha256({ archiveSha256: { [archive]: 'sha256:' + sum } }, archive));
  // Унаследованное свойство объекта суммой не считается.
  assert.throws(() => expectedSha256({ archiveSha256: {} }, 'toString'), /нет закреплённой суммы/);
});

// --- pin-checksums -----------------------------------------------------------

function release(version, override = {}) {
  return {
    tag_name: `v${version}`,
    assets: ARCHIVES.map((name, i) => ({
      name,
      state: 'uploaded',
      digest: `sha256:${String(i).repeat(64).toUpperCase()}`,
      ...(override[name] || {}),
    })),
  };
}

test('закрепление: три архива с digest — три суммы в package.json', () => {
  const pkg = { name: 'x', version: '1.2.3' };
  const pinned = pinChecksums(release('1.2.3'), pkg);
  assert.equal(pinned.version, '1.2.3');
  assert.deepEqual(Object.keys(pinned.archiveSha256).sort(), [...ARCHIVES].sort());
  ARCHIVES.forEach((name, i) => assert.equal(pinned.archiveSha256[name], String(i).repeat(64)));
  assert.equal(pkg.archiveSha256, undefined, 'исходный объект не меняется');
});

test('закрепление: архива ещё нет или он выкладывается — «не готово»', () => {
  const pkg = { version: '1.2.3' };
  const r = release('1.2.3');
  r.assets.pop();
  assert.throws(() => pinChecksums(r, pkg), NotReadyError);
  const open = release('1.2.3', { [ARCHIVES[0]]: { state: 'open' } });
  assert.throws(() => pinChecksums(open, pkg), NotReadyError);
});

test('закрепление: нет или испорчен digest, чужой выпуск — ошибка, не ожидание', () => {
  const pkg = { version: '1.2.3' };
  for (const digest of [undefined, null, '', `sha512:${'0'.repeat(128)}`, 'sha256:abc']) {
    const r = release('1.2.3', { [ARCHIVES[1]]: { digest } });
    assert.throws(() => pinChecksums(r, pkg), (e) => !(e instanceof NotReadyError));
  }
  assert.throws(() => pinChecksums(release('1.2.4'), pkg), (e) => !(e instanceof NotReadyError));
});

test('закрепление: коды выхода и запись файла', () => {
  const dir = tempDir();
  const pkgPath = path.join(dir, 'package.json');
  const relPath = path.join(dir, 'release.json');
  const write = (r) => fs.writeFileSync(relPath, JSON.stringify(r));
  fs.writeFileSync(pkgPath, JSON.stringify({ name: 'x', version: '1.2.3' }));

  const r = release('1.2.3');
  r.assets.pop();
  write(r);
  assert.equal(pinMain([relPath, pkgPath]), EXIT_NOT_READY);
  assert.equal(JSON.parse(fs.readFileSync(pkgPath, 'utf8')).archiveSha256, undefined);

  write(release('1.2.3', { [ARCHIVES[2]]: { digest: null } }));
  assert.equal(pinMain([relPath, pkgPath]), 1);
  assert.equal(JSON.parse(fs.readFileSync(pkgPath, 'utf8')).archiveSha256, undefined);

  write(release('1.2.3'));
  assert.equal(pinMain([relPath, pkgPath]), 0);
  assert.equal(Object.keys(JSON.parse(fs.readFileSync(pkgPath, 'utf8')).archiveSha256).length, 3);
});

test('закрепление: пустой digest у выложенного архива — ожидание только с --wait-digest', () => {
  const dir = tempDir();
  const pkgPath = path.join(dir, 'package.json');
  const relPath = path.join(dir, 'release.json');
  const write = (r) => fs.writeFileSync(relPath, JSON.stringify(r));
  fs.writeFileSync(pkgPath, JSON.stringify({ name: 'x', version: '1.2.3' }));
  const pkg = { version: '1.2.3' };

  for (const digest of [undefined, null, '']) {
    const r = release('1.2.3', { [ARCHIVES[0]]: { digest } });
    assert.throws(() => pinChecksums(r, pkg), DigestPendingError);
    write(r);
    assert.equal(pinMain([relPath, pkgPath]), 1, 'без флага — прежний отказ');
    assert.equal(pinMain(['--wait-digest', relPath, pkgPath]), EXIT_DIGEST_PENDING);
    assert.equal(JSON.parse(fs.readFileSync(pkgPath, 'utf8')).archiveSha256, undefined);
  }
  // Испорченный digest ждать бесполезно и с флагом.
  write(release('1.2.3', { [ARCHIVES[0]]: { digest: 'sha256:abc' } }));
  assert.equal(pinMain(['--wait-digest', relPath, pkgPath]), 1);
  // Архив ещё выкладывается — «не готово» и с флагом.
  write(release('1.2.3', { [ARCHIVES[0]]: { state: 'open', digest: null } }));
  assert.equal(pinMain(['--wait-digest', relPath, pkgPath]), EXIT_NOT_READY);
  // Лишний аргумент — ошибка использования.
  assert.equal(pinMain(['--wait-digest', relPath, pkgPath, 'x']), 1);

  write(release('1.2.3'));
  assert.equal(pinMain(['--wait-digest', relPath, pkgPath]), 0);
  assert.equal(Object.keys(JSON.parse(fs.readFileSync(pkgPath, 'utf8')).archiveSha256).length, 3);
});

// --- postinstall целиком, сеть подменена ------------------------------------

const key = `${process.platform}-${process.arch}`;
const target = TARGETS[key];

// Настоящий архив под текущую платформу с бинарником-пустышкой внутри.
function platformArchive() {
  const dir = tempDir();
  fs.writeFileSync(path.join(dir, target.bin), 'not a real binary');
  const tar = process.platform === 'win32'
    ? path.join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'tar.exe')
    : 'tar';
  execFileSync(tar, ['-a', '-cf', target.archive, target.bin], { cwd: dir });
  const file = path.join(dir, target.archive);
  return { file, sum: sha256(fs.readFileSync(file)) };
}

function runPostinstall(sums, archiveFile) {
  const pkgDir = tempDir();
  fs.mkdirSync(path.join(pkgDir, 'scripts'));
  fs.copyFileSync(path.join(SCRIPTS, 'postinstall.js'), path.join(pkgDir, 'scripts', 'postinstall.js'));
  const pkg = { name: 'fake', version: '9.9.9' };
  if (sums) pkg.archiveSha256 = sums;
  fs.writeFileSync(path.join(pkgDir, 'package.json'), JSON.stringify(pkg));
  const marker = path.join(pkgDir, 'downloads.txt');
  const res = spawnSync(
    process.execPath,
    ['--require', STUB, path.join(pkgDir, 'scripts', 'postinstall.js')],
    {
      cwd: pkgDir,
      encoding: 'utf8',
      env: { ...process.env, CODE_INDEX_TEST_ARCHIVE: archiveFile, CODE_INDEX_TEST_MARKER: marker },
    }
  );
  const binDir = path.join(pkgDir, 'bin');
  return {
    status: res.status,
    stderr: res.stderr,
    downloaded: fs.existsSync(marker),
    installed: fs.existsSync(path.join(binDir, target.bin)),
    archiveLeft: fs.existsSync(path.join(binDir, target.archive)),
  };
}

test('postinstall: верная сумма — бинарник распакован', { skip: !target && `нет цели ${key}` }, () => {
  const { file, sum } = platformArchive();
  const r = runPostinstall({ [target.archive]: sum }, file);
  assert.equal(r.status, 0, r.stderr);
  assert.equal(r.installed, true);
  assert.equal(r.archiveLeft, false);
});

test('postinstall: несовпадение — отказ до распаковки', { skip: !target && `нет цели ${key}` }, () => {
  const { file } = platformArchive();
  const r = runPostinstall({ [target.archive]: '0'.repeat(64) }, file);
  assert.equal(r.status, 1);
  assert.equal(r.downloaded, true);
  assert.equal(r.installed, false);
  assert.equal(r.archiveLeft, false);
});

test('postinstall: суммы нет — отказ без скачивания', { skip: !target && `нет цели ${key}` }, () => {
  const { file } = platformArchive();
  for (const sums of [null, {}, { [target.archive]: '' }]) {
    const r = runPostinstall(sums, file);
    assert.equal(r.status, 1);
    assert.equal(r.downloaded, false);
    assert.equal(r.installed, false);
  }
});
