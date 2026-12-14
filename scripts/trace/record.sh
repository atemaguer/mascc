#!/usr/bin/env bash
# Record the strace fixture of crates/stig/lang/tests/traced.rs (run inside the container, by container-test.sh
# --record): an opaque shell command in a clean workspace /tmp/w (the test reads it as /w).
set -euo pipefail
out=$1
w=/tmp/w
rm -rf $w && mkdir -p $w/app $w/tests && cd $w
git init -q && git config user.email t@t && git config user.name t
printf 'RATE = 3\n\n\ndef scale(x):\n    return x * RATE\n' > app/config.py
printf 'from app.config import scale\n\n\ndef area(w, h):\n    return scale(w) * h\n' > app/util.py
: > app/__init__.py
: > tests/__init__.py
printf 'import unittest\nfrom app.util import area\n\n\nclass T(unittest.TestCase):\n    def test_area(self):\n        self.assertEqual(area(1, 2), 6)\n' > tests/test_util.py
printf 'line one\nline two\nline three\nline four\n' > notes.txt
git add -A && git commit -qm init
syscalls=$(python3 -c 'import re; print(re.search(r"STRACE_SYSCALLS: &str =\s*\"([^\"]+)\"", open("/src/crates/stig/core/src/trace.rs").read()).group(1))')
strace -f --seccomp-bpf -qq -y -s 0 -e trace="$syscalls" -o /tmp/raw.strace bash -c '
python3 -m unittest -q 2>/dev/null
python3 - <<PY
f = open("notes.txt"); f.seek(9); f.read(9)
open("report.txt", "w").write("ok\n")
open("/tmp/scratch", "w").write("x")
PY
git status --short >/dev/null
sed -i "s/RATE = 3/RATE = 4/" app/config.py'
{
  echo "# Recorded with $(strace -V | head -1) (Linux $(uname -m)) by scripts/trace/record.sh; lines that name no file"
  echo "# of /w and no process event were dropped, and a few toolchain reads were kept. See tests/traced.rs."
  sed "s#/tmp/w#/w#g" /tmp/raw.strace | awk '/\/w|execve|clone|chdir|unfinished|resumed|\/tmp\/scratch/ {print; next} /\/usr\/lib\/python3/ && n < 12 {print; n++}'
} > "$out"
