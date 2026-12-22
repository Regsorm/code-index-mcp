'use strict';
// Подменяет https.get для тестов postinstall.js: сети нет. Если задан
// CODE_INDEX_TEST_ARCHIVE, «скачивание» отдаёт этот локальный файл; каждый
// вызов отмечается строкой в файле CODE_INDEX_TEST_MARKER.
const fs = require('fs');
const https = require('https');
const { EventEmitter } = require('events');

function offline() {
  throw new Error('Сеть в тестах отключена');
}

https.get = function get(url, options, cb) {
  const callback = typeof options === 'function' ? options : cb;
  const req = new EventEmitter();
  process.nextTick(() => {
    if (process.env.CODE_INDEX_TEST_MARKER) {
      fs.appendFileSync(process.env.CODE_INDEX_TEST_MARKER, `${url}\n`);
    }
    const source = process.env.CODE_INDEX_TEST_ARCHIVE;
    if (!source) {
      req.emit('error', new Error('Сеть в тестах отключена'));
      return;
    }
    const res = fs.createReadStream(source);
    res.statusCode = 200;
    res.headers = {};
    callback(res);
  });
  return req;
};
https.request = offline;
