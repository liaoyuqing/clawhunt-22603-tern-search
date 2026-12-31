#!/usr/bin/env python3
import sys, glob
req = sys.argv[1] if len(sys.argv) > 1 else '01'
for f in sorted(glob.glob('REQ-%s-*.md' % req)):
    print('=== %s ===' % f)
    print(open(f, encoding='utf-8').read())
