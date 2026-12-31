#!/usr/bin/env python3
"""Sanitize JSON evidence: walk parsed values and replace host absolute paths.
Writes valid UTF-8 JSON with escaped separators (never raw control chars)."""
import json, re, sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DRIVE = re.compile(r'[A-Za-z]:[\\/][^"\'\r\n]*')

def scrub(s):
    def repl(m):
        v = m.group(0)
        if '22603' in v:
            v = re.sub(r'.*?22603[\\/](repo[\\/])?', '', v)
            return '<task>/' + v.replace('\\', '/')
        return '<host-path>'
    return DRIVE.sub(repl, s)

def walk(o):
    if isinstance(o, str):
        return scrub(o)
    if isinstance(o, list):
        return [walk(x) for x in o]
    if isinstance(o, dict):
        return {k: walk(v) for k, v in o.items()}
    return o

def main():
    targets = sys.argv[1:] or [str(ROOT)]
    changed = []
    for base in targets:
        b = Path(base)
        files = [b] if b.is_file() else [p for p in b.rglob('*.json') if p.is_file()]
        for p in files:
            try:
                rel = p.relative_to(ROOT).as_posix()
            except ValueError:
                continue
            if '/vendor/' in rel or rel.startswith('.git/') or rel.startswith('mutants/base/') or rel.startswith('mutants/V3work/') or rel.startswith('build/'):
                continue
            try:
                data = json.loads(p.read_text(encoding='utf-8-sig'))
            except Exception:
                continue
            new = walk(data)
            if new != data:
                p.write_text(json.dumps(new, indent=2) + '\n', encoding='utf-8')
                changed.append(rel)
    print(json.dumps({'changed': changed, 'count': len(changed)}, indent=2))

if __name__ == '__main__':
    main()
