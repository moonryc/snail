#!/usr/bin/env python3
"""Regression proof: a contended usage .lock aliases code_file.
After the fix this test must pass (no byte/mtime/mode change, same CLI result).
"""
import fcntl
import os
from pathlib import Path
import stat
import subprocess
import tempfile
import time

BINARY = Path(os.environ['SNAIL_TEST_BINARY'])
def snapshot(p):
    s = p.stat()
    return (p.read_bytes(), s.st_mtime_ns, stat.S_IMODE(s.st_mode))

start=time.monotonic()
with tempfile.TemporaryDirectory(prefix='readonly-regression-') as temp:
    root=Path(temp)
    source=root/'usage.jsonl.lock'
    source.write_text('function f(x: number): number { return x; }\n')
    source.chmod(0o600)
    home=root/'home'; home.mkdir()
    tmp=root/'tmp'; tmp.mkdir()
    before=snapshot(source)
    env=dict(os.environ,HOME=str(home),TMPDIR=str(tmp),SNAIL_USAGE_LOG=str(root/'usage.jsonl'))
    with source.open('ab') as lock:
        fcntl.flock(lock,fcntl.LOCK_EX)
        out=subprocess.run([str(BINARY),'init','--lang','ts','--code-file',str(source),'--lines','1-1'],cwd=root,env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,timeout=5)
        assert out.returncode==0, out.stderr
    after=snapshot(source)
    print(f'exit={out.returncode} elapsed={time.monotonic()-start:.4f}s bytes={len(before[0])}->{len(after[0])} mtime_changed={before[1]!=after[1]} mode_unchanged={before[2]==after[2]}',flush=True)
    assert after==before, 'init mutated its read-only --code-file via usage .lock drop-marker append'
