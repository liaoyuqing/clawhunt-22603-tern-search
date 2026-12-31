#!/usr/bin/env node
// Check that a patch only touches the allowed paths.
import fs from 'node:fs';
const patch = process.argv[2] || 'solution/reference.patch';
const allowed = [/^src\/engine\/(rt|bitmap|merge|index)\.rs$/, /^tests\//, /^src\/engine\/[a-z_]+\.rs$/];
const txt = fs.readFileSync(patch, 'utf8');
const files = [...txt.matchAll(/^diff --git a\/(\S+) b\//gm)].map(m => m[1]);
const bad = files.filter(f => !allowed.some(re => re.test(f)));
fs.writeFileSync('evidence/diff-scope.txt', ['PATCH ' + patch, ...files.map(f => 'changed path ' + f), bad.length ? 'OUT OF SCOPE: ' + bad.join(', ') : 'scope ok'].join('\n') + '\n');
console.log(files.length + ' files changed; out_of_scope=' + bad.length);
process.exit(bad.length ? 1 : 0);
