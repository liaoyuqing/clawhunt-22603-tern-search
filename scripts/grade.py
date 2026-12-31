#!/usr/bin/env python3
"""Grade a Tern candidate: starter, reference or a candidate patch.
"""
import argparse, hashlib, json, os, re, shutil, subprocess, sys, time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WS = ROOT / 'environment' / 'workspace'
HIDDEN = ROOT / 'tests' / 'hidden.rs'
PATCHES = {'starter': None, 'reference': ROOT / 'solution' / 'reference.patch'}

def cargo_env():
    env = dict(os.environ)
    env.pop('RUSTC_WRAPPER', None)
    return env

def find_cargo():
    for c in [os.environ.get('CARGO'), os.path.expanduser('~/.cargo/bin/cargo.exe'), '/root/.cargo/bin/cargo']:
        if c and Path(c).exists():
            return c
    found = shutil.which('cargo')
    if found:
        return found
    raise SystemExit('cargo not found')

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--arm', default='starter')
    ap.add_argument('--base', default=None, help='starter|reference (default: reference for candidate, starter otherwise)')
    ap.add_argument('--patch', default=None)
    ap.add_argument('--out', default=str(ROOT / 'evidence' / 'grade.json'))
    args = ap.parse_args()
    cargo = find_cargo()
    work = Path(os.environ.get('TERN_WORK', str(ROOT / 'build' / ('grade-' + args.arm + '-' + str(os.getpid())))))
    if work.exists():
        shutil.rmtree(work)
    shutil.copytree(WS, work)
    patch = None
    base = args.base or ('reference' if args.arm in ('candidate', 'mutant') else args.arm)
    if base == 'reference':
        ptmp = subprocess.run(['git', 'init', '-q'], cwd=work, capture_output=True, text=True)
        cp = subprocess.run(['git', 'apply', '--ignore-whitespace', str(PATCHES['reference'])], cwd=work, capture_output=True, text=True)
        if cp.returncode != 0:
            print('REF_PATCH_APPLY_FAILED', cp.stderr[-2000:])
            sys.exit(2)
    if args.arm == 'candidate':
        if not args.patch:
            raise SystemExit('candidate arm needs --patch')
        patch = Path(args.patch)
    if patch is not None:
        if not patch.exists():
            raise SystemExit('patch not found: %s' % patch)
        cp = subprocess.run(['git', 'init', '-q'], cwd=work, capture_output=True, text=True)
        cp = subprocess.run(['git', 'apply', '--ignore-whitespace', str(patch)], cwd=work, capture_output=True, text=True)
        if cp.returncode != 0:
            print('PATCH_APPLY_FAILED', cp.stderr[-2000:])
            sys.exit(2)
    shutil.copyfile(HIDDEN, work / 'tests' / 'hidden.rs')
    env = cargo_env()
    env['CARGO_TARGET_DIR'] = str(ROOT / 'build' / 'target' / args.arm)
    t0 = time.time()
    cp = subprocess.run([cargo, 'test', '--offline', '--locked', '--test', 'hidden', '--', '--test-threads=1'], cwd=work, capture_output=True, text=True, env=env)
    out = cp.stdout + cp.stderr
    wall = round(time.time() - t0, 2)
    cases = []
    for line in out.splitlines():
        m = re.match(r'^test\s+(\S+)\s+\.\.\.\s+(ok|FAILED|ignored)$', line.strip())
        if m:
            cases.append({'name': m.group(1), 'ok': m.group(2) == 'ok', 'status': m.group(2)})
    passed = sum(1 for c in cases if c['ok'])
    failed = sum(1 for c in cases if c['status'] == 'FAILED')
    ignored = sum(1 for c in cases if c['status'] == 'ignored')
    all_pass = bool(cases) and passed == len(cases) and ignored == 0
    result = {
        'arm': args.arm,
        'patch': str(patch) if patch else None,
        'patch_sha256': hashlib.sha256(patch.read_bytes()).hexdigest() if patch else None,
        'exit_code': cp.returncode,
        'wall_seconds': wall,
        'cases_total': len(cases),
        'cases_passed': passed,
        'cases_failed': failed,
        'cases_ignored': ignored,
        'all_pass': all_pass,
        'cases': sorted(cases, key=lambda c: c['name']),
        'failed_names': [c['name'] for c in cases if not c['ok']],
        'ignored_names': [c['name'] for c in cases if c['status'] == 'ignored'],
        'raw_tail': out[-4000:],
    }
    outp = Path(args.out)
    outp.parent.mkdir(parents=True, exist_ok=True)
    outp.write_text(json.dumps(result, indent=2), encoding='utf-8')
    print('GRADE arm=%s passed=%d/%d all_pass=%s exit=%d wall=%.2fs' % (args.arm, passed, len(cases), str(all_pass).lower(), cp.returncode, wall))
    print('cases passed:', sorted([c['name'] for c in cases if c['ok']]))
    print('cases failed:', result['failed_names'])
    for c in cases:
        print('CASE %s %s' % ('PASS' if c['ok'] else 'FAIL', c['name']))
    sys.exit(0 if all_pass else 1)

if __name__ == '__main__':
    main()