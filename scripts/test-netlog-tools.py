#!/usr/bin/env python3
import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import json
import os
import stat
import unittest

ROOT = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('collector', ROOT / 'netlog-collector.py')
collector = importlib.util.module_from_spec(spec)
spec.loader.exec_module(collector)
extract_spec = importlib.util.spec_from_file_location('extractor', ROOT / 'netlog-extract.py')
extractor = importlib.util.module_from_spec(extract_spec)
extract_spec.loader.exec_module(extractor)
PREFIX = b'<134>1 - vibra kernel - LOG - '


class NetlogTools(unittest.TestCase):
    def test_valid_binary_chunk(self):
        r=collector.decode_record(PREFIX+b'run=0000000000000001 stream=boot offset=2 lost=2 hex=00ff0a')
        self.assertEqual(bytes.fromhex(r['hex']),b'\x00\xff\n')
        self.assertEqual(r['offset'],2)

    def test_invalid_records(self):
        record=PREFIX+b'run=0000000000000001 stream=boot offset=0 lost=0 hex=ff'
        for bad in [record+b'\n', record.replace(b'hex=ff',b'hex=f'), record.replace(b'hex=ff',b'hex=gg'),
                    record.replace(b'lost=0',b'lost=1'),record.replace(b'boot',b'../../../x'),
                    record.replace(b'hex=ff',b'hex='+b'ff'*193),
                    record.replace(b'offset=0',b'offset=18446744073709551616')]:
            with self.assertRaises(ValueError):collector.decode_record(bad)

    def test_extract_reordering_duplicate_and_gap(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp); archive=root/'capture.jsonl'; output=root/'shell.log'
            def record(offset, data):
                return dict(source='10.0.2.15',run='1',stream='shell',offset=offset,hex=data.hex())
            archive.write_text('\n'.join(json.dumps(r) for r in [record(4,b'ef'),record(0,b'ab'),record(0,b'ab')])+'\n')
            args=[sys.executable,str(ROOT/'netlog-extract.py'),str(archive),'--source','10.0.2.15',
                  '--run','1','--stream','shell','--output',str(output)]
            result=subprocess.run(args,capture_output=True)
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertEqual(output.read_bytes(),b'ab\n[Vibra missing 2 bytes at offset 2]\nef')
            self.assertNotEqual(subprocess.run(args,capture_output=True).returncode,0)

    @staticmethod
    def record(offset, data):
        return dict(source='10.0.2.15',run='1',stream='shell',offset=offset,hex=data.hex())

    def test_extract_private_permissions_with_permissive_umask(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp); archive=root/'capture.jsonl'; output=root/'private.log'
            archive.write_text(json.dumps(self.record(0,b'secret'))+'\n')
            previous=os.umask(0)
            try:
                self.assertEqual(extractor.extract(archive,'10.0.2.15','1','shell',output),(6,0))
            finally:
                os.umask(previous)
            self.assertEqual(stat.S_IMODE(output.stat().st_mode),0o600)

    def test_overlaps_must_agree_before_output_creation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp); archive=root/'capture.jsonl'; output=root/'private.log'
            records=[self.record(2,b'cdef'),self.record(0,b'abcd'),self.record(3,b'd')]
            archive.write_text('\n'.join(map(json.dumps,records))+'\n')
            self.assertEqual(extractor.extract(archive,'10.0.2.15','1','shell',output),(6,0))
            self.assertEqual(output.read_bytes(),b'abcdef')
            output.unlink()
            records[0]=self.record(2,b'XXef')
            archive.write_text('\n'.join(map(json.dumps,records))+'\n')
            with self.assertRaisesRegex(ValueError,'overlapping'):
                extractor.extract(archive,'10.0.2.15','1','shell',output)
            self.assertFalse(output.exists())

    def test_extract_rejects_invalid_offsets_types_and_oversized_lines(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp); archive=root/'capture.jsonl'; output=root/'private.log'
            for offset in [True,-1,1<<64,(1<<64)-1,'0',None]:
                archive.write_text(json.dumps(self.record(offset,b'a'))+'\n')
                with self.subTest(offset=offset),self.assertRaises(ValueError):
                    extractor.extract(archive,'10.0.2.15','1','shell',output)
                self.assertFalse(output.exists())
            for encoded in ['', ' ', 'ff '*193, 'FF', '0']:
                record=self.record(0,b'a');record['hex']=encoded
                archive.write_text(json.dumps(record)+'\n')
                with self.subTest(hex=encoded),self.assertRaises(ValueError):
                    extractor.extract(archive,'10.0.2.15','1','shell',output)
            archive.write_text('x'*(extractor.MAX_LINE+10000))
            with self.assertRaisesRegex(ValueError,'oversized'):
                extractor.extract(archive,'10.0.2.15','1','shell',output)
            archive.write_text('[]\n')
            with self.assertRaisesRegex(ValueError,'object'):
                extractor.extract(archive,'10.0.2.15','1','shell',output)
            self.assertFalse(output.exists())

    def test_extract_limits_unique_chunks_even_for_one_byte_payloads(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp); archive=root/'capture.jsonl'; output=root/'private.log'
            archive.write_text('\n'.join(json.dumps(self.record(n,b'x')) for n in range(4))+'\n')
            previous=extractor.MAX_CHUNKS
            extractor.MAX_CHUNKS=3
            try:
                with self.assertRaisesRegex(ValueError,'chunks'):
                    extractor.extract(archive,'10.0.2.15','1','shell',output)
            finally:
                extractor.MAX_CHUNKS=previous
            self.assertFalse(output.exists())

    def test_collector_rejects_end_offset_overflow(self):
        with self.assertRaises(ValueError):
            collector.decode_record(PREFIX+b'run=0000000000000001 stream=boot offset=18446744073709551615 lost=0 hex=ff')


if __name__ == '__main__':unittest.main()
