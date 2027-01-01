#!/usr/bin/env python3
"""Receive Vibra plaintext UDP syslog records and save a loss-detectable JSONL archive."""
import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import socket

RECORD = re.compile(rb'<134>1 - vibra kernel - LOG - run=([0-9a-f]{16}) stream=(boot|shell) offset=([0-9]{1,20}) lost=([0-9]{1,20}) hex=([0-9a-f]{2,384})')


def decode_record(data):
    match = RECORD.fullmatch(data)
    if match is None or len(match[5]) % 2:
        raise ValueError('invalid Vibra syslog record')
    offset, lost = int(match[3]), int(match[4])
    if offset > (1 << 64)-1 or lost > offset or offset > (1 << 64)-1 - len(match[5]) // 2:
        raise ValueError('invalid byte offset')
    return dict(run=match[1].decode(), stream=match[2].decode(), offset=offset,
                lost=lost, hex=match[5].decode())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bind', default='127.0.0.1', help='explicitly set 0.0.0.0 for remote hosts')
    parser.add_argument('--port', default=5514, type=int)
    parser.add_argument('--source', help='accept only this source IPv4 address')
    parser.add_argument('--output', required=True, type=Path, help='new JSONL file, never overwritten')
    args = parser.parse_args()
    if not 1 <= args.port <= 65535:
        parser.error('port must be in 1..65535')
    # Open only after binding, so bind errors do not leave an empty output file.
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as server:
        server.bind((args.bind, args.port))
        with os.fdopen(os.open(args.output, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), 'w', encoding='utf-8') as output:
            print(f'Listening on {args.bind} UDP {args.port}, writing {args.output}', flush=True)
            try:
                while True:
                    data, peer = server.recvfrom(2048)
                    if args.source and peer[0] != args.source:
                        continue
                    try:
                        record = decode_record(data)
                    except ValueError:
                        continue
                    record.update(source=peer[0], source_port=peer[1],
                                  received=datetime.now(timezone.utc).isoformat())
                    output.write(json.dumps(record, separators=(',', ':')) + '\n')
                    output.flush()
            except KeyboardInterrupt:
                pass


if __name__ == '__main__':
    main()
