const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { stripTypeScriptTypes } = require('node:module');
const { test } = require('node:test');

// Load the actual client module; transport and translations are outside this unit.
const source = fs.readFileSync(path.join(__dirname, 'src/api/client.ts'), 'utf8')
  .replace(/^import[\s\S]*?;\r?\n/gm, '')
  .replace(/import\.meta\.env\.VITE_API_BASE_URL/g, "''")
  .replace(/^export /gm, '');
let clientOptions;
const { ApiRequestError, unwrapEnvelope } = vm.runInNewContext(
  stripTypeScriptTypes(source) + '\n;({ ApiRequestError, unwrapEnvelope });',
  { createClient: options => { clientOptions = options; return { use() {} }; },
    fetchWithTimeout() {}, t: key => key },
);

function error(status, payload, httpFailure = true) {
  const response = { ok: !httpFailure, status };
  try {
    unwrapEnvelope(httpFailure ? { response, error: payload } : { response, data: payload });
  } catch (value) { return value; }
  assert.fail('Expected an API error');
}

test('normal HTTP business errors retain the expired challenge code and message', () => {
  for (const code of [400004, '400004']) {
    const value = error(400, { status: 'fail', code, message: 'Challenge expired' });
    assert.ok(value instanceof ApiRequestError);
    assert.equal(value.status, 400);
    assert.equal(value.code, 400004);
    assert.equal(value.message, 'Challenge expired');
  }
});

test('HTTP-success failure envelopes and missing data preserve business metadata', () => {
  for (const payload of [
    { status: 'fail', code: 400003, message: 'Please try a fresh code', data: false },
    { status: 'success', code: 400004, message: 'No challenge', data: null },
  ]) {
    const value = error(200, payload, false);
    assert.equal(value.code, payload.code);
    assert.equal(value.status, 200);
    assert.equal(value.message, payload.message);
  }
});

test('unstructured failures and old constructor calls remain compatible', () => {
  for (const payload of [null, {}, 'Unavailable', { code: {} }, { code: 'NaN' }, { code: 1.5 }]) {
    const value = error(503, payload);
    assert.equal(value.status, 503);
    assert.equal(value.code, undefined);
    assert.equal(value.message, 'common.requestFailed');
  }
  const previous = new ApiRequestError('Old call', 403);
  assert.equal(previous.message, 'Old call');
  assert.equal(previous.status, 403);
  assert.equal(previous.code, undefined);
});

test('successful false, zero and empty-string values remain valid', () => {
  assert.equal(clientOptions.headers.Accept, 'application/json');
  for (const data of [false, 0, '', [], {}]) {
    assert.equal(unwrapEnvelope({ response: { ok: true, status: 200 }, data: { status: 'success', data } }), data);
  }
});
