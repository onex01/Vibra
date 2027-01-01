#!/usr/bin/env python3
"""Host-only checks for SSH key preparation using temporary OpenSSH keys."""
import base64
import importlib.util
from pathlib import Path
import stat
import subprocess
import tempfile
import unittest

spec = importlib.util.spec_from_file_location('prepare_ssh', Path(__file__).with_name('prepare-ssh-keys.py'))
keys = importlib.util.module_from_spec(spec)
spec.loader.exec_module(keys)


class KeyPreparationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.directory = tempfile.TemporaryDirectory(prefix='vibra-key-tests-')
        cls.root = Path(cls.directory.name)
        for name, password in [('host', ''), ('client', ''), ('encrypted', 'test-only-passphrase')]:
            subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', password,
                            '-f', str(cls.root / name)], check=True)

    @classmethod
    def tearDownClass(cls):
        cls.directory.cleanup()

    def test_generated_host_seed_matches_openssh_and_pins_endpoint(self):
        output = self.root / 'generated'
        keys.prepare(output, self.root / 'client.pub', '192.0.2.10', 2222)
        self.assertEqual(len((output / 'host.seed').read_bytes()), 32)
        self.assertEqual((output / 'known_hosts').read_bytes(),
                         b'[192.0.2.10]:2222 ' + (output / 'host.pub').read_bytes())
        self.assertEqual((output / 'authorized.pub').read_bytes().split()[:2],
                         (self.root / 'client.pub').read_bytes().split()[:2])
        self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o700)
        self.assertEqual({p.name for p in output.iterdir()},
                         {'host.seed', 'host.pub', 'authorized.pub', 'known_hosts'})
        for item in output.iterdir():
            self.assertEqual(stat.S_IMODE(item.stat().st_mode), 0o600)

    def test_seed_conversion_matches_qemu_ssh_fixture(self):
        source = Path(__file__).with_name('qemu-ssh-test.py')
        test_spec = importlib.util.spec_from_file_location('qemu_ssh_fixture', source)
        fixture = importlib.util.module_from_spec(test_spec)
        test_spec.loader.exec_module(fixture)
        private = self.root / 'host'
        seed, _ = keys.extract_seed(private.read_bytes())
        self.assertEqual(seed, fixture.host_seed(private))

    def test_existing_host_key_exports_same_seed_and_public_key(self):
        output = self.root / 'existing'
        seed, public = keys.extract_seed((self.root / 'host').read_bytes())
        keys.prepare(output, self.root / 'client.pub', '192.0.2.10', 22, self.root / 'host')
        self.assertEqual((output / 'host.seed').read_bytes(), seed)
        blob, _ = keys.public_key((output / 'host.pub').read_bytes())
        self.assertEqual(blob, public)
        self.assertTrue((output / 'known_hosts').read_bytes().startswith(b'192.0.2.10 ssh-ed25519 '))

    def test_existing_directory_and_files_are_never_overwritten(self):
        output = self.root / 'untouched'
        output.mkdir()
        marker = output / 'host.seed'
        marker.write_bytes(b'keep me')
        with self.assertRaises(FileExistsError):
            keys.prepare(output, self.root / 'client.pub', '192.0.2.10', 22)
        self.assertEqual(marker.read_bytes(), b'keep me')
        self.assertEqual(list(output.iterdir()), [marker])

    def test_encrypted_and_truncated_private_keys_are_rejected(self):
        with self.assertRaises(keys.KeyMaterialError):
            keys.extract_seed((self.root / 'encrypted').read_bytes())
        original = (self.root / 'host').read_bytes()
        for truncated in (b'', original[:30], original[:-25]):
            with self.subTest(length=len(truncated)), self.assertRaises(keys.KeyMaterialError):
                keys.extract_seed(truncated)
        output = self.root / 'failed'
        with self.assertRaises(keys.KeyMaterialError):
            keys.prepare(output, self.root / 'client.pub', '192.0.2.10', 22, self.root / 'encrypted')
        self.assertFalse(output.exists())

    def test_container_mismatch_and_invalid_padding_are_rejected(self):
        lines = (self.root / 'host').read_bytes().splitlines()
        raw = bytearray(base64.b64decode(b''.join(lines[1:-1])))
        original = bytes(raw)
        # Mismatch the two checkints inside the unencrypted private string.
        reader = keys.Reader(raw)
        reader.take(15)
        for _ in range(3):
            reader.field()
        reader.integer()
        reader.field()
        reader.integer()
        raw[reader.offset] ^= 1
        def container(data):
            return b'-----BEGIN OPENSSH PRIVATE KEY-----\n' + base64.b64encode(data) + b'\n-----END OPENSSH PRIVATE KEY-----\n'
        with self.assertRaises(keys.KeyMaterialError):
            keys.extract_seed(container(raw))
        raw = bytearray(original)
        raw[-1] = 0
        with self.assertRaises(keys.KeyMaterialError):
            keys.extract_seed(container(raw))
        with self.assertRaises(keys.KeyMaterialError):
            keys.extract_seed(container(original + b'\0'))

    def test_public_key_contract_rejects_multiple_keys_options_and_controls(self):
        valid = (self.root / 'client.pub').read_bytes()
        for bad in [valid + valid, b'no-port-forwarding ' + valid, b'ssh-rsa AAAA\n',
                    b'\0' + valid, valid + b'\0', valid + b'x' * 1024, b'\xff']:
            with self.subTest(input_length=len(bad)), self.assertRaises(keys.KeyMaterialError):
                keys.public_key(bad)
        self.assertEqual(keys.public_key(b'# comment\n\n' + valid)[0], keys.public_key(valid)[0])

    def test_host_field_refuses_known_hosts_injection(self):
        self.assertEqual(keys.host_field('::1', 22), '::1')
        self.assertEqual(keys.host_field('::1', 2222), '[::1]:2222')
        self.assertEqual(keys.host_field('vibra.example', 22), 'vibra.example')
        for host in ['one two', '192.0.2.10\nother', '*.example', '|1|hashed', '[::1]',
                     '::1%bad,host', 'user@example', 'foo/bar', '']:
            with self.subTest(host=host), self.assertRaises(keys.KeyMaterialError):
                keys.host_field(host, 22)
        for port in (0, -1, 65536):
            with self.assertRaises(keys.KeyMaterialError):
                keys.host_field('192.0.2.10', port)


if __name__ == '__main__':
    unittest.main()
