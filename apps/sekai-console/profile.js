const draft = /^sekai-draft-(?:session|workspace)-[0-9]+$/;

export function profileData(storage) {
  const drafts = {};
  for (const key of Object.keys(storage)) {
    if (draft.test(key)) drafts[key] = JSON.parse(storage.getItem(key));
  }
  return {
    version: 1, drafts,
    templates: JSON.parse(storage.getItem('sekai-templates') ?? '[]'),
    aliases: JSON.parse(storage.getItem('sekai-device-names') ?? '{}'),
  };
}

const object = value => value && typeof value === 'object' && !Array.isArray(value);
const string = value => typeof value === 'string';

export function mergeProfile(storage, profile) {
  if (profile?.version !== 1 || !object(profile.drafts) ||
      !Array.isArray(profile.templates) || !object(profile.aliases)) throw new Error('迁移文件格式无效');
  for (const [key, value] of Object.entries(profile.drafts)) {
    if (!draft.test(key) || !object(value) || !string(value.text) ||
        (value.references && (!Array.isArray(value.references) ||
          value.references.some(ref => !string(ref?.name) || !string(ref.text)))) ||
        storage.getItem(key) !== null) continue;
    const { text, mode, model, plan, references } = value;
    storage.setItem(key, JSON.stringify({ text, mode: string(mode) ? mode : 'plan',
      model: string(model) ? model : '', plan: string(plan) ? plan : '', references: references ?? [] }));
  }
  const current = profileData(storage);
  const templates = new Map(current.templates.map(item => [item.name, item]));
  for (const item of profile.templates) {
    if (!string(item?.name) || !string(item.task) || templates.has(item.name)) continue;
    const { name, task, output, checks, mode } = item;
    templates.set(name, { name, task, output: string(output) ? output : '',
      checks: string(checks) ? checks : '', mode: string(mode) ? mode : 'plan' });
  }
  storage.setItem('sekai-templates', JSON.stringify([...templates.values()].slice(0, 30)));
  const aliases = Object.fromEntries(Object.entries(profile.aliases).filter(([, value]) => string(value)));
  storage.setItem('sekai-device-names', JSON.stringify({ ...aliases, ...current.aliases }));
}

export function exportProfile(storage) {
  const source = new Blob([JSON.stringify(profileData(storage), null, 2)], { type: 'application/json' });
  const url = URL.createObjectURL(source);
  const link = document.createElement('a');
  link.download = 'sekai-console-profile.json';
  link.href = url;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}
