#!/usr/bin/env python3
"""Sanitize evidence logs/JSON: replace host absolute paths with placeholders."""
import re, sys, json, os
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PATH_RE = re.compile(r'[A-Za-z]:\\\\[^\r\n]*')

def sanitize(text):
    # Only replace a drive-letter path when a directory separator follows the
    # colon; a bare drive colon would be ambiguous (e.g. an escaped quote).
    def repl(m):
        s = m.group(0)
        return '<host-path>' if re.match(r'[A-Za-z]:[\\/]', s) else s
    out = PATH_RE.sub(repl, text)
    return out

def main():
    targets = sys.argv[1:] or [str(ROOT)]
    changed = []
    for base in targets:
        b = Path(base)
        files = [b] if b.is_file() else [p for p in b.rglob('*') if p.is_file()]
        for p in files:
            try:
                rel = p.relative_to(ROOT).as_posix()
            except ValueError:
                continue
            if '/vendor/' in rel or rel.startswith('.git/') or rel.startswith('mutants/base/') or rel.startswith('mutants/V3work/') or rel.startswith('build/'):
                continue
            if p.suffix.lower() not in ('.md', '.json', '.log', '.txt', '.jsonl'):
                continue
            try:
                txt = p.read_text(encoding='utf-8')
            except UnicodeDecodeError:
                continue
            new = sanitize(txt)
            if new != txt:
                p.write_text(new, encoding='utf-8')
                changed.append(rel)
    print(json.dumps({'changed': changed, 'count': len(changed)}, indent=2))

if __name__ == '__main__':
    main()
