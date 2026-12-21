const assert = require('node:assert/strict');
const { Client } = require('pg');
const { load } = require('./src/load.cjs');
assert.equal(process.env.PGHOST, undefined);
assert.equal(process.env.PGDATABASE, undefined);
assert.equal(process.env.PGUSER, undefined);
assert.equal(process.env.PGPASSWORD, undefined);
assert.equal(process.env.PGPORT, undefined);
assert.equal(process.env.PGSERVICE, undefined);
assert.equal(process.env.OTHER_DATABASE_URL, undefined);
assert.equal(process.env.NODE_OPTIONS, undefined);
(async () => {
  const client = new Client({ connectionString: process.env.DATABASE_URL });
  await client.connect();
  try {
    assert.deepEqual(await load(client), [1,2,3,4,5].map(id => ({id, parent_id:id})));
  } finally {
    await client.end();
  }
})().catch(() => { process.exitCode = 1; });
