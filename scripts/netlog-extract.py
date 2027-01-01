#!/usr/bin/env python3
"""Extract one source/run/stream from a Vibra JSONL capture, reporting missing bytes."""
import argparse
import json
import os
from pathlib import Path

MAX_LINE = 4096
MAX_BYTES = 16 * 1024 * 1024
MAX_CHUNKS = 100_000
MAX_OFFSET = (1 << 64) - 1


def load_chunks(archive, source, run, stream):
    chunks, total = {}, 0
    with Path(archive).open(encoding='utf-8') as capture:
        while True:
            # A bounded readline rejects an unterminated hostile line before
            # allocating the complete line or passing it to the JSON parser.
            line = capture.readline(MAX_LINE + 1)
            if not line:
                break
            if len(line) > MAX_LINE:
                raise ValueError('oversized archive line')
            record = json.loads(line)
            if not isinstance(record, dict):
                raise ValueError('archive record must be an object')
            if (record.get('source'), record.get('run'), record.get('stream')) != (source, run, stream):
                continue
            offset = record.get('offset')
            encoded = record.get('hex')
            if type(offset) is not int or not 0 <= offset <= MAX_OFFSET:
                raise ValueError('invalid chunk offset')
            if not isinstance(encoded, str) or not 2 <= len(encoded) <= 384 or len(encoded) % 2:
                raise ValueError('invalid chunk encoding')
            if any(c not in '0123456789abcdef' for c in encoded):
                raise ValueError('invalid chunk encoding')
            data = bytes.fromhex(encoded)
            if offset > MAX_OFFSET - len(data):
                raise ValueError('chunk end exceeds the offset range')
            if offset in chunks and chunks[offset] != data:
                raise ValueError('conflicting chunks, separate captures from different boots')
            if offset not in chunks:
                total += len(data)
                if total > MAX_BYTES or len(chunks) >= MAX_CHUNKS:
                    raise ValueError('capture exceeds 16 MiB or 100000 chunks, split it before extracting')
                chunks[offset] = data
    if not chunks:
        raise ValueError('no matching records')
    ordered = sorted(chunks.items())
    cursor, tail = 0, b''
    # Validate all overlaps before creating an output file. Different packet
    # boundaries can overlap and must agree about every already received byte.
    for offset, data in ordered:
        if offset > cursor:
            tail = b''
        overlap = min(len(data), max(0, cursor - offset))
        if overlap:
            start = offset - (cursor - len(tail))
            if start < 0 or tail[start:start + overlap] != data[:overlap]:
                raise ValueError('conflicting overlapping chunks, separate captures from different boots')
        tail = (tail + data[overlap:])[-192:]
        cursor = max(cursor, offset + len(data))
    return ordered


def extract(archive, source, run, stream, destination):
    ordered = load_chunks(archive, source, run, stream)
    cursor, gaps = 0, 0
    # Console logs can include secrets. Enforce 0600 independently of umask.
    descriptor = os.open(destination, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(descriptor, 'wb') as output:
            for offset, data in ordered:
                if offset > cursor:
                    missing = offset - cursor
                    output.write(f'\n[Vibra missing {missing} bytes at offset {cursor}]\n'.encode())
                    gaps += missing
                skip = max(0, cursor - offset)
                output.write(data[skip:])
                cursor = max(cursor, offset + len(data))
    except BaseException:
        Path(destination).unlink(missing_ok=True)
        raise
    return cursor, gaps


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('archive', type=Path)
    parser.add_argument('--source', required=True)
    parser.add_argument('--run', required=True)
    parser.add_argument('--stream', required=True, choices=('boot', 'shell'))
    parser.add_argument('--output', required=True, type=Path)
    args = parser.parse_args()
    cursor, gaps = extract(args.archive, args.source, args.run, args.stream, args.output)
    print(f'Extracted through offset {cursor}, missing {gaps} bytes, tail loss cannot be detected')


if __name__ == '__main__':
    main()
