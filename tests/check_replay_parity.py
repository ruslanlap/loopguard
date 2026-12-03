"""Compare the native replay command with Python on the shared fixtures."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def main():
    binary = Path(sys.argv[1]).resolve(strict=True)
    cases = [json.loads(line) for line in (ROOT / 'tests/replay-cases.jsonl').read_text(encoding='utf-8').splitlines()]
    for case in cases:
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            shutil.copytree(ROOT / 'fixtures', work / 'fixtures')
            for name, contents in case.get('files', {}).items():
                file = work / name
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(contents.encode())
            original = subprocess.run([sys.executable, ROOT / 'loopguard.py', *case['args']], cwd=work, capture_output=True, timeout=5)
            native = subprocess.run([binary, *case['args']], cwd=work, capture_output=True, timeout=5)
            for field in ('returncode', 'stdout', 'stderr'):
                expected, actual = getattr(original, field), getattr(native, field)
                if actual != expected:
                    raise SystemExit(f"{case['name']}: {field}\nPython: {expected!r}\nRust:   {actual!r}")
    print(f'{len(cases)}/{len(cases)} replay cases match')


if __name__ == '__main__':
    main()
