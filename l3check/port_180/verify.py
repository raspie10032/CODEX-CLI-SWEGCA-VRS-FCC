#!/usr/bin/env python3
# Re-reads built asars (26.1209 has two: app.asar + webview.asar) and checks each against its pristine source:
#  - header: same members, unchanged members have identical entries, changed members differ only in size/offset/integrity
#  - integrity: every changed member's hash and block hashes recomputed from the output file
#  - bytes: the original data region is copied verbatim; changed members are appended after it
#  - syntax: node --check on every changed .js member read back from the output; the changed json member must parse
#
# usage: verify_1209.py SRC_APP OUT_APP SRC_WEB OUT_WEB
import hashlib
import json
import subprocess
import sys
from pathlib import Path

from asar_lib import members, read_index

NODE = 'node'
WORK = Path(__file__).resolve().parent / 'verify-js'
WORK.mkdir(exist_ok=True)


def strip(tree):
    out = {}
    for name, entry in tree['files'].items():
        if 'files' in entry:
            out[name] = strip(entry)
        elif 'offset' in entry:
            out[name] = '*'
        else:
            out[name] = entry
    return out


def verify(source, output):
    print(f'== {output.name}  (source {source})')
    with source.open('rb') as a, output.open('rb') as b:
        abase, aindex = read_index(a)
        bbase, bindex = read_index(b)
        aent = dict(members(aindex))
        bent = dict(members(bindex))
        assert aent.keys() == bent.keys(), 'member sets differ'
        assert strip(aindex) == strip(bindex), 'tree differs outside members'
        data_size = source.stat().st_size - abase
        changed = []
        for path, ae in aent.items():
            be = bent[path]
            if ae == be:
                continue
            diff_keys = {k for k in set(ae) | set(be) if ae.get(k) != be.get(k)}
            assert diff_keys <= {'size', 'offset', 'integrity'}, (path, diff_keys)
            assert {k for k in ae['integrity'] if ae['integrity'][k] != be['integrity'][k]} <= {'hash', 'blocks'}
            changed.append(path)
        print('changed members:', len(changed))
        a.seek(abase)
        b.seek(bbase)
        remaining = data_size
        while remaining:
            n = min(remaining, 8 << 20)
            x, y = a.read(n), b.read(n)
            assert x == y, 'data region differs'
            remaining -= n
        print('original data region of', data_size, 'bytes copied verbatim')
        total_new = 0
        for path in sorted(changed):
            be = bent[path]
            assert int(be['offset']) >= data_size
            b.seek(bbase + int(be['offset']))
            data = b.read(be['size'])
            total_new += len(data)
            integ = be['integrity']
            assert hashlib.sha256(data).hexdigest() == integ['hash'], path
            blocks = [hashlib.sha256(data[i:i + integ['blockSize']]).hexdigest()
                      for i in range(0, len(data), integ['blockSize'])]
            assert blocks == integ['blocks'], path
            if path.endswith('.js'):
                target = WORK / (Path(path).name + '.mjs')
                target.write_bytes(data)
                subprocess.run([NODE, '--check', str(target)], check=True)
            elif path.endswith('.json'):
                new = json.loads(data.decode('utf-8'))
                a.seek(abase + int(aent[path]['offset']))
                old = json.loads(a.read(aent[path]['size']).decode('utf-8'))
                gone = sorted(set(old) - set(new))
                gone_sub = sorted(set(old['oneByteSourceHashes']) - set(new['oneByteSourceHashes']))
                assert gone == gone_sub and set(new) <= set(old), (gone, gone_sub)
                assert all(new[k] == old[k] for k in new if k != 'oneByteSourceHashes')
                print('  json: entries removed', gone, 'oneByteSourceHashes removed', gone_sub)
            a.seek(abase + int(aent[path]['offset']))
            old_len = aent[path]['size']
            print(f'  ok {path}  {old_len} -> {len(data)} ({len(data) - old_len:+d})  sha256 {integ["hash"][:16]}')
        assert output.stat().st_size == bbase + data_size + total_new, 'unexpected trailing bytes'
        print('file size', output.stat().st_size, '= header', bbase, '+ data', data_size, '+ appended', total_new)
        print('VERIFY_OK', output.name)


if __name__ == '__main__':
    verify(Path(sys.argv[1]), Path(sys.argv[2]))
    verify(Path(sys.argv[3]), Path(sys.argv[4]))
