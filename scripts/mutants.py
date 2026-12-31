#!/usr/bin/env python3
"""Create the five mutant candidates (V1-V5) by applying targeted edits, then
call grade.py on each and record which hidden cases catch it.
"""
import json, os, re, shutil, stat, subprocess, sys, time
from pathlib import Path

def rmtree(p):
    def onerr(func, path, exc):
        os.chmod(path, stat.S_IWRITE)
        func(path)
    shutil.rmtree(p, onerror=onerr)


ROOT = Path(__file__).resolve().parent.parent
WS = ROOT / 'environment' / 'workspace'
OUT = ROOT / 'mutants'
BASE = OUT / 'base'

def sh(cmd, cwd):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)

def prepare_base():
    if BASE.exists():
        rmtree(BASE)
    shutil.copytree(WS, BASE)
    sh(['git', 'init', '-q'], BASE)
    sh(['git', 'add', '-A'], BASE)
    sh(['git', '-c', 'user.email=a@b', '-c', 'user.name=a', 'commit', '-q', '-m', 'starter'], BASE)
    cp = sh(['git', 'apply', '--ignore-whitespace', str(ROOT / 'solution' / 'reference.patch')], BASE)
    assert cp.returncode == 0, cp.stderr
    sh(['git', 'add', '-A'], BASE)
    sh(['git', '-c', 'user.email=a@b', '-c', 'user.name=a', 'commit', '-q', '-m', 'reference'], BASE)

def read(rel):
    return (BASE / rel).read_text(encoding='utf-8')

def write(rel, txt):
    (BASE / rel).write_text(txt, encoding='utf-8')

def v1():
    t = read('src/engine/rt.rs')
    old = "[DEDUP_BLOCK]"
    old = '''pub fn merge_hits(mut mem: Vec<Hit>, disk: Vec<Hit>) -> Vec<Hit> {
    mem.extend(disk);
    let mut hits = dedup_by_key(mem);
    sort_hits(&mut hits);
    hits
}'''
    new = '''pub fn merge_hits(mut mem: Vec<Hit>, disk: Vec<Hit>) -> Vec<Hit> {
    mem.extend(disk);
    // V1: the sort is kept but the per-key dedup is dropped, so the same key
    // shows up once per layer / version.
    let mut hits = mem;
    sort_hits(&mut hits);
    hits
}'''
    assert old in t, 'v1 anchor'
    write('src/engine/rt.rs', t.replace(old, new))

def v2():
    t = read('src/engine/index.rs')
    old = '''        let mem_hits = {
            let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.mem.query(q)?
        };
        let view = {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            set.clone_view()
        };
        let outcome = query_disk(&view, q)?;
        let disk = outcome.hits;
        self.counters.queries.fetch_add(1, Ordering::SeqCst);
        self.counters
            .tombstone_lookups
            .fetch_add(outcome.tombstone_lookups, Ordering::SeqCst);
        Ok(merge_hits(mem_hits, disk))'''
    new = '''        // V2: query the on-disk bitmap-filtered layer only; the in-memory
        // layer is omitted so notes deleted in memory keep showing up.
        let view = {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            set.clone_view()
        };
        let outcome = query_disk(&view, q)?;
        let disk = outcome.hits;
        self.counters.queries.fetch_add(1, Ordering::SeqCst);
        self.counters
            .tombstone_lookups
            .fetch_add(outcome.tombstone_lookups, Ordering::SeqCst);
        Ok(disk)'''
    assert old in t, 'v2 anchor'
    write('src/engine/index.rs', t.replace(old, new))

def v3():
    t = read('src/engine/index.rs')
    old = '''        let fixed: BTreeMap<u64, BitSet> =
            bitmaps.iter().map(|(k, v)| (*k, (**v).clone())).collect();
        let plan = plan_copy_filtered(&segments, &fixed);'''
    new = '''        // V3: the merge does not pin the bitmap it reads; it takes a fresh
        // snapshot of the LIVE bitmaps when the copy plan is built, and the
        // publish step does not re-check racing deletes, so a delete that
        // lands mid-merge is lost when the rebuilt segment is published.
        let fixed: BTreeMap<u64, BitSet> = {
            let set = self.segment_set.read().unwrap_or_else(|e| e.into_inner());
            set.bitmaps
                .iter()
                .map(|(k, v)| (*k, (**v).clone()))
                .collect()
        };
        let plan = plan_copy_filtered(&segments, &fixed);
        std::thread::sleep(std::time::Duration::from_millis(8));'''
    assert old in t, 'v3 anchor'
    t = t.replace(old, new)
    old2 = '''            for e in &plan.entries {
                if plan.deleted_since(e, &current) {
                    dropped += 1;
                    continue;
                }
                surviving.push((e.doc.key.clone(), e.doc.seq, e.doc.body.clone()));
            }'''
    new2 = '''            for e in &plan.entries {
                let _ = &current;
                surviving.push((e.doc.key.clone(), e.doc.seq, e.doc.body.clone()));
            }'''
    assert old2 in t, 'v3 anchor2'
    write('src/engine/index.rs', t.replace(old2, new2))

def v4():
    t = read('src/engine/index.rs')
    old = '''        {
            // Single write-lock swap: readers see the old set or the new set,
            // never a half-swapped mixture.
            let mut set = self.segment_set.write().unwrap_or_else(|e| e.into_inner());
            *set = new_set;
        }'''
    new = '''        // V4: clear and refill the visible set in two separate write-lock
        // acquisitions; a reader can observe the empty half-swapped state.
        {
            let mut set = self.segment_set.write().unwrap_or_else(|e| e.into_inner());
            set.segments.clear();
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
        {
            let mut set = self.segment_set.write().unwrap_or_else(|e| e.into_inner());
            *set = new_set;
        }'''
    assert old in t, 'v4 anchor'
    write('src/engine/index.rs', t.replace(old, new))

def v5():
    t = read('src/engine/index.rs')
    old = '''    /// Return a handle sharing the same state.
    pub fn handle(&self) -> EngineHandle {'''
    new = '''    /// V5: the feature is effectively absent: the engine never mounts the
    /// in-memory layer, so only the frozen baseline remains.
    /// Return a handle sharing the same state.
    pub fn handle(&self) -> EngineHandle {'''
    assert old in t, 'v5 anchor'
    t = t.replace(old, new)
    # remove memory hooks from add/delete/query
    t = t.replace('''        let mem_seq = rt.mem.insert(&doc.key, &doc.body);
        rt.memory_keys.insert(doc.key.clone(), mem_seq);
        rt.buffer.push(doc.key, seq, doc.body);''', '''        // V5: no in-memory layer; the write only reaches the buffer.
        let _ = &doc.key;
        rt.buffer.push(doc.key, seq, doc.body);''')
    t = t.replace('''        let mem_hits = {
            let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.mem.query(q)?
        };''', '''        let mem_hits: Vec<Hit> = Vec::new();''')
    write('src/engine/index.rs', t)

MUTANTS = {
    'V1_duplicate_hits': v1,
    'V2_no_memory_delete_filter': v2,
    'V3_unpinned_bitmap_snapshot': v3,
    'V4_non_atomic_set_swap': v4,
    'V5_no_memory_layer': v5,
}

def main():
    OUT.mkdir(exist_ok=True)
    prepare_base()
    results = []
    for name, fn in MUTANTS.items():
        sh(['git', 'checkout', '--', '.'], BASE)
        fn()
        patch = OUT / (name + '.patch')
        diff = sh(['git', '-c', 'core.autocrlf=false', 'diff', 'HEAD'], BASE).stdout
        patch.write_bytes(diff.replace('\r\n', '\n').encode('utf-8'))
        outj = OUT / (name + '.grade.json')
        cp = subprocess.run([sys.executable, str(ROOT / 'scripts' / 'grade.py'), '--arm', 'candidate', '--patch', str(patch.resolve()), '--out', str(outj)], capture_output=True, text=True)
        data = json.loads(outj.read_text(encoding='utf-8')) if outj.exists() else {}
        failed = data.get('failed_names', [])
        results.append({'mutant': name, 'patch': name + '.patch', 'cases_total': data.get('cases_total', 0), 'cases_passed': data.get('cases_passed', 0), 'all_pass': data.get('all_pass', True), 'caught': len(failed) > 0, 'failed_count': len(failed), 'failed_cases': failed, 'first_output': (data.get('raw_tail') or '')[-600:]})
    sh(['git', 'checkout', '--', '.'], BASE)
    summary = {'mutants': results, 'all_caught': all(r['caught'] for r in results)}
    (OUT / 'mutants.json').write_text(json.dumps(summary, indent=2), encoding='utf-8')
    for r in results:
        print('MUTANT %s caught=%s failed=%d/%d names=%s' % (r['mutant'], str(r['caught']).lower(), r['failed_count'], r['cases_total'], r['failed_cases']))
    print('all_caught=%s' % str(summary['all_caught']).lower())
    sys.exit(0 if summary['all_caught'] else 1)

if __name__ == '__main__':
    main()