// i18n completeness check (M12): every locale must carry the same key set,
// and every literal t('...') reference must exist in its dictionary.
// Run: node tools/check-i18n.mjs   (exit 1 on any gap)
import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('..', import.meta.url));
let failures = 0;
const fail = (msg) => { console.error('FAIL', msg); failures++; };

function tsEntries(path) {
  const s = readFileSync(path, 'utf8');
  const out = new Map();
  for (const m of s.matchAll(/['"]([a-zA-Z0-9_.]+)['"]\s*:\s*(['"])((?:\\.|(?!\2).)*)\2/g)) {
    out.set(m[1], m[3]);
  }
  return out;
}
// R7/C2-L5: placeholder consistency + empty translations.
function placeholders(v) {
  return new Set([...String(v).matchAll(/\{[a-zA-Z_][a-zA-Z0-9_]*\}|:[a-zA-Z_][a-zA-Z0-9_]*/g)].map((m) => m[0]));
}
function checkValues(name, entrySets) {
  const langs = Object.keys(entrySets);
  const allKeys = new Set(langs.flatMap((l) => [...entrySets[l].keys()]));
  for (const key of allKeys) {
    let ref = null;
    for (const lang of langs) {
      const v = entrySets[lang].get(key);
      if (v === undefined) continue;
      if (String(v).trim() === '') fail(`${name}/${lang} empty translation: ${key}`);
      const ph = placeholders(v);
      if (ref === null) ref = ph;
      else if ([...ph].sort().join() !== [...ref].sort().join()) {
        fail(`${name}/${lang} placeholder mismatch ${key}: [${[...ph]}] vs [${[...ref]}]`);
      }
    }
  }
}
function checkSet(name, sets) {
  const base = new Set(Object.values(sets).flatMap((s) => [...s.keys()]));
  for (const [lang, set] of Object.entries(sets)) {
    const missing = [...base].filter((k) => !set.has(k));
    if (missing.length) fail(`${name}/${lang} missing ${missing.length}: ${missing.slice(0, 10).join(', ')}`);
  }
  console.log(`${name}: ${base.size} keys x ${Object.keys(sets).length} locales`);
  return base;
}

const langs = ['en-US', 'zh-CN', 'zh-TW', 'ar-SA', 'es-ES', 'fr-FR', 'ja-JP', 'ru-RU'];
const msgSets = {}, backSets = {};
for (const l of langs) {
  msgSets[l] = tsEntries(join(root, `web-user/src/locales/messages/${l}.ts`));
  backSets[l] = new Map(Object.entries(JSON.parse(readFileSync(join(root, `web-user/src/locales/backend/${l}.json`), 'utf8'))));
}
const msgBase = checkSet('web-user/messages', msgSets);
checkSet('web-user/backend', backSets);
checkValues('web-user/messages', msgSets);
checkValues('web-user/backend', backSets);

const adminSets = { zh: tsEntries(join(root, 'web-admin/src/i18n/zh.ts')), en: tsEntries(join(root, 'web-admin/src/i18n/en.ts')) };
checkValues('web-admin', adminSets);
const adminBase = checkSet('web-admin', adminSets);

// t('literal') references must exist.
function* walk(dir) {
  for (const e of readdirSync(dir, { withFileTypes: true })) {
    const p = join(dir, e.name);
    if (e.isDirectory()) {
      if (e.name !== 'locales' && e.name !== 'i18n') yield* walk(p);
    } else if (/\.(tsx?|jsx?)$/.test(e.name)) yield p;
  }
}
for (const [app, base] of [['web-user', msgBase], ['web-admin', adminBase]]) {
  for (const file of walk(join(root, `${app}/src`))) {
    const s = readFileSync(file, 'utf8');
    // R7/C2-L5: single, double, and template-literal t() references
    // (template literals with ${} are dynamic and skipped).
    for (const m of s.matchAll(/\bt\(\s*['"`]([a-zA-Z][a-zA-Z0-9_.]*)['"`]/g)) {
      if (!base.has(m[1])) fail(`${app} t('${m[1]}') not in dictionary (${file.slice(root.length)})`);
    }
    // Dynamic t(`prefix.${x}`): prefix must exist in dictionary.
    for (const m of s.matchAll(/\bt\(\s*`([a-zA-Z][a-zA-Z0-9_.]*)\$\{/g)) {
      if (![...base].some((k) => k.startsWith(m[1]))) {
        fail(`${app} dynamic t(\`${m[1]}\${...}\`) prefix not in dictionary (${file.slice(root.length)})`);
      }
    }
    // Hardcoded English aria-labels bypass i18n.
    for (const m of s.matchAll(/aria-label="([A-Za-z][^"]*)"/g)) {
      if (m[1].includes('切换语言')) continue;
      fail(`${app} hardcoded aria-label="${m[1]}" (${file.slice(root.length)})`);
    }
  }
}
if (failures) { console.error(`${failures} i18n failure(s)`); process.exit(1); }
console.log('i18n OK');
