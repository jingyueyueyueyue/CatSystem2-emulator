"""Inject AAudio route failures into the production output implementation."""
from __future__ import annotations
import argparse
from datetime import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from zoneinfo import ZoneInfo

ROOT = Path(__file__).resolve().parents[2]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--root', type=Path, default=ROOT)
    parser.add_argument('--output', type=Path)
    args = parser.parse_args()
    root = args.root.resolve()
    stamp = datetime.now(ZoneInfo('Asia/Shanghai'))
    evidence = ROOT / 'archive' / stamp.strftime('%Y-%m') / stamp.strftime('%Y%m%d_%H%M%S_aaudio_regression')
    evidence.mkdir(parents=True)
    fixture = Path(__file__).with_name('android_audio_disconnect.rs').read_text(encoding='utf8')
    # Frozen runtime build snapshots need the maintained ABI fixture beside
    # their exact audio source. Keep the generated harness in the archive.
    production = root / 'simulator/crates/player/src/audio_android.rs'
    standby = production.with_name('audio_android_standby.rs')
    workers = production.with_name('audio_workers.rs')
    fixture = fixture.replace('../../simulator/crates/player/src/audio_android.rs', production.as_posix())
    fixture = fixture.replace('../../simulator/crates/player/src/audio_workers.rs', workers.as_posix())
    harness = evidence / '20261209_android_audio_disconnect.rs'
    harness.write_text(fixture, encoding='utf8')
    hashes = {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in [production, standby, workers]}
    binary = evidence / '20261209_android_audio_disconnect.exe'
    rustc = Path.home() / '.cargo/bin/rustc.exe'
    compiler = Path('C:/msys64/mingw64/bin/gcc.exe')
    env = os.environ.copy()
    env['PATH'] = str(compiler.parent) + os.pathsep + env.get('PATH', '')
    commands = [
        [str(rustc), '--edition=2024', '--test', str(harness), '-C', 'linker=' + str(compiler), '-o', str(binary)],
        [str(binary), '--test-threads=1', '--nocapture'],
    ]
    output = ''
    code = 0
    for index, command in enumerate(commands):
        log = evidence / f'20261209_step_{index}.log'
        with log.open('wb') as stream:
            result = subprocess.run(command, env=env, cwd=root, stdout=stream, stderr=subprocess.STDOUT)
        output = log.read_text(encoding='utf8', errors='replace')
        code = result.returncode
        if code:
            break
    match = re.search(r'test result: ok\. (\d+) passed; 0 failed', output)
    consistent = all(hashlib.sha256(Path(p).read_bytes()).hexdigest() == digest for p, digest in hashes.items())
    passed = code == 0 and match is not None and int(match[1]) >= 11 and consistent
    report = {'status': 'passed' if passed else 'failed', 'timestamp': stamp.isoformat(timespec='seconds'),
              'tests_passed': int(match[1]) if match else 0, 'production_source_hashes': hashes,
              'source_consistent': consistent, 'commands': commands, 'exit_code': code,
              'evidence': str(evidence), 'real_device_tested': False}
    text = json.dumps(report, ensure_ascii=True, indent=2) + '\n'
    (evidence / 'report.json').write_text(text, encoding='utf8')
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(text, encoding='utf8')
    print(text)
    if not passed:
        print(output[-16000:], file=sys.stderr)
        raise SystemExit(1)


if __name__ == '__main__':
    main()
