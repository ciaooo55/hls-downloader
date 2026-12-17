"""Sandbox-only end-to-end transfer cost with normal and large HTTP headers."""
import argparse
import hashlib
import json
import os
from pathlib import Path
from validation_workspace import test_tmp
import statistics
import uuid
from compare_v7_sequential_io import transfer


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--baseline', type=Path, required=True)
    parser.add_argument('--candidate', type=Path, required=True)
    parser.add_argument('--report', type=Path, required=True)
    parser.add_argument('--large-get-only', action='store_true')
    args = parser.parse_args()
    assert os.environ.get('HLS_VM_ACCEPTANCE') == '1', 'Sandbox only'
    engines = {'baseline-a': args.baseline, 'baseline-b': args.baseline,
               'candidate': args.candidate}
    result = {'passed': False, 'samples': [], 'medians': {},
              'scope': 'Core-only 128 MiB GET and POST without server Range support' +
                       '; loopback; not TLS, full-product or IDM/AB parity',
              'sha256': {name: hashlib.sha256(path.read_bytes()).hexdigest()
                         for name, path in engines.items()}}
    root = test_tmp()/('http-headers-'+uuid.uuid4().hex)
    names = list(engines)
    args.report.parent.mkdir(parents=True, exist_ok=True)
    try:
        methods = ('GET',) if args.large_get_only else ('GET', 'POST')
        for method in methods:
            for padding in ((32768,) if args.large_get_only else (0, 32768)):
                key = f'{method}-{padding}'
                for number in range(3):
                    for name in names[number:] + names[:number]:
                        folder = root/f'{key}-{number}-{name}'
                        value = transfer(engines[name], folder, method, 65536, header_bytes=padding)
                        result['samples'].append({'variant': name, 'round': number+1,
                                                  'method': method, **value})
                        args.report.write_text(json.dumps(result, indent=2), encoding='utf-8')
                result['medians'][key] = {
                    name: {field: statistics.median(row[field] for row in result['samples']
                            if row['variant'] == name and row['method'] == method
                            and row['header_padding_bytes'] == padding)
                           for field in ('elapsed_seconds', 'cpu_seconds', 'rss_bytes')}
                    for name in names}
        result['passed'] = True
    finally:
        args.report.write_text(json.dumps(result, indent=2), encoding='utf-8')


if __name__ == '__main__':
    main()
