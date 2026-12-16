const assert = require('node:assert/strict');
const { test } = require('node:test');
const { routes } = require('../src/api.cjs');

test('business APIs validate record IDs and keep user input out of route structure', () => {
  assert.throws(() => routes.readSession({ id: '1/../state' }));
  assert.throws(() => routes.changePlugin({ id: 'example', action: 'upgrade' }));
  assert.throws(() => routes.submitRun({ id: 1, request_id: 'r', prompt: '任务', allow_changes: 'true' }));
  assert.deepEqual(routes.decideApproval({ id: 3, approval: 'r', approved: false }),
    ['runs/3/approval', { id: 'r', approved: false }]);
  assert.equal(routes.previewFile({ id: 3, path: 'a&b.txt' })[0], 'workspaces/3/file?path=a%26b.txt');
});

test('Edge profile migration preserves records already stored in Electron', async () => {
  const { mergeProfile, profileData } = await import('../../sekai-console/profile.js');
  const storage = {
    'sekai-draft-session-1': JSON.stringify({ text: 'keep' }),
    'sekai-device-names': JSON.stringify({ w1: 'keep' }),
    'sekai-templates': JSON.stringify([{ name: 'T', task: 'keep' }]),
  };
  Object.defineProperties(storage, {
    getItem: { value: key => storage[key] ?? null },
    setItem: { value: (key, value) => { storage[key] = value; } },
  });
  mergeProfile(storage, { version: 1, drafts: { 'sekai-draft-session-1': { text: 'incoming' },
    'sekai-draft-session-2': { text: 'imported' }, 'sekai-token': { text: 'invalid' } },
    templates: [{ name: 'T', task: 'incoming' }, { name: 'U', task: 'imported' }],
    aliases: { w1: 'incoming', w2: 'imported' } });
  const result = profileData(storage);
  assert.equal(result.drafts['sekai-draft-session-1'].text, 'keep');
  assert.equal(result.drafts['sekai-draft-session-2'].text, 'imported');
  assert.deepEqual(result.templates.map(item => item.task), ['keep', 'imported']);
  assert.deepEqual(result.aliases, { w1: 'keep', w2: 'imported' });
  assert.equal(storage['sekai-token'], undefined);
});
