async function load(client) {
  const parents = (await client.query('SELECT id FROM parents ORDER BY id')).rows;
  const result = [];
  for (const parent of parents) {
    result.push(...(await client.query('SELECT id, parent_id FROM children WHERE parent_id = $1 ORDER BY id', [parent.id])).rows);
  }
  return result;
}
module.exports = { load };
