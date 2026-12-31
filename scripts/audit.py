#!/usr/bin/env python3
"""Audit the Tern task package: patch directory, hard-coded doc ids, seed and
test hashes, secret scan. Writes evidence/audit.json and exits 0 when ok."""
import hashlib, json, re, sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SEED = 'seed-tern-18'

def sha(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()

def main():
    problems = []
    report = {'seed': SEED, 'checks': {}}
    patches = {'reference': ROOT / 'solution' / 'reference.patch'}
    for name in ['V1_duplicate_hits', 'V2_no_memory_delete_filter', 'V3_unpinned_bitmap_snapshot', 'V4_non_atomic_set_swap', 'V5_no_memory_layer']:
        patches[name] = ROOT / 'mutants' / (name + '.patch')
    patch_info = {}
    for name, p in patches.items():
        if not p.exists() or p.stat().st_size == 0:
            problems.append('missing or empty patch: ' + name)
        else:
            patch_info[name] = {'sha256': sha(p), 'bytes': p.stat().st_size}
    report['checks']['patches'] = patch_info
    hard = []
    for sub in ['tests', 'solution']:
        for p in (ROOT / sub).rglob('*'):
            if p.is_file() and p.suffix in ('.rs', '.py', '.mjs', '.md'):
                txt = p.read_text(encoding='utf-8', errors='ignore')
                for m in re.finditer(r'doc-[0-9]{4,}', txt):
                    hard.append({'file': str(p.relative_to(ROOT)), 'match': m.group(0)})
    report['checks']['hardcoded_doc_ids'] = hard
    if hard:
        problems.append('hard-coded doc id in tests/solution: %d' % len(hard))
    hidden = ROOT / 'tests' / 'hidden.rs'
    smoke = ROOT / 'environment' / 'workspace' / 'tests' / 'smoke.rs'
    gen = ROOT / 'environment' / 'workspace' / 'src' / 'engine' / 'gen.rs'
    report['checks']['test_hashes'] = {
        'hidden_rs': {'sha256': sha(hidden), 'bytes': hidden.stat().st_size},
        'smoke_rs': {'sha256': sha(smoke), 'bytes': smoke.stat().st_size},
        'gen_rs': {'sha256': sha(gen), 'bytes': gen.stat().st_size},
    }
    report['checks']['seed_used_in_tests'] = ('18' in hidden.read_text(encoding='utf-8'))
    report['checks']['seed_doc'] = SEED
    secret_re = re.compile(r'(cph_[A-Za-z0-9]{8,}|gh[pou]_[A-Za-z0-9]{20,}|Authorization\s*:\s*Bearer)', re.I)
    hits = []
    for p in ROOT.rglob('*'):
        if not p.is_file():
            continue
        rel = p.relative_to(ROOT).as_posix()
        if '/vendor/' in rel or rel.startswith('.git/') or rel.startswith('build/') or rel.startswith('mutants/base/'):
            continue
        if p.suffix.lower() in ('.rs', '.py', '.mjs', '.md', '.yaml', '.yml', '.json', '.toml', '.txt'):
            txt = p.read_text(encoding='utf-8', errors='ignore')
            if secret_re.search(txt):
                hits.append(rel)
    report['checks']['secret_hits'] = hits
    if hits:
        problems.append('secret pattern found: %s' % hits)
    required = ['instruction.md', 'REQ-01-visible-writes.md', 'REQ-02-delete-bitmap.md', 'REQ-03-merge-cleanup.md',
                'rubric/rubric.yaml', 'blocking.yaml', 'milestones.yaml', 'docs/graph.mmd', 'solution/reference.patch',
                'environment/workspace/Cargo.toml', 'tests/hidden.rs', 'scripts/grade.py', 'scripts/mutants.py']
    missing = [x for x in required if not (ROOT / x).exists()]
    report['checks']['missing_required'] = missing
    leak = ROOT / 'environment' / 'workspace' / 'tests' / 'hidden.rs'
    report['checks']['hidden_in_workspace'] = leak.exists()
    if leak.exists():
        problems.append('hidden tests must not be shipped inside environment/workspace')
    if missing:
        problems.append('missing required files: %s' % missing)
    report['ok'] = not problems
    report['problems'] = problems
    out = ROOT / 'evidence' / 'audit.json'
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(report, indent=2), encoding='utf-8')
    print(json.dumps({'ok': report['ok'], 'problems': problems}, indent=2))
    sys.exit(0 if report['ok'] else 1)

if __name__ == '__main__':
    main()