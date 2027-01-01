#!/usr/bin/env python3
"""Prepare a private Vibra host seed and pinned OpenSSH client configuration."""
import argparse
import base64
import binascii
import ipaddress
import os
from pathlib import Path
import re
import struct
import subprocess
import sys
import tempfile

MAX_KEY_FILE = 65536
PUBLIC_PREFIX = b'\0\0\0\x0bssh-ed25519\0\0\0\x20'


class KeyMaterialError(ValueError):
    """Invalid or unsupported SSH key material."""


def read_bounded(path, limit):
    with Path(path).open('rb') as source:
        data = source.read(limit + 1)
    if len(data) > limit:
        raise KeyMaterialError('key file exceeds the supported size')
    return data


def public_key(data):
    """Match the kernel's single-key, bounded OpenSSH input contract."""
    if len(data) > 1024 or any(b < 32 and b not in (9, 10, 13) or b == 127 for b in data):
        raise KeyMaterialError('invalid public key file')
    try:
        text = data.decode('utf-8')
    except UnicodeDecodeError:
        raise KeyMaterialError('public key is not UTF-8') from None
    lines = [line for line in text.splitlines() if line.strip() and not line.lstrip().startswith('#')]
    if len(lines) != 1:
        raise KeyMaterialError('expected exactly one authorized public key')
    fields = lines[0].split()
    if len(fields) < 2 or fields[0] != 'ssh-ed25519' or len(fields[1]) != 68:
        raise KeyMaterialError('expected an OpenSSH ssh-ed25519 public key without options')
    try:
        blob = base64.b64decode(fields[1], validate=True)
    except (binascii.Error, ValueError):
        raise KeyMaterialError('invalid public key base64') from None
    if len(blob) != 51 or not blob.startswith(PUBLIC_PREFIX):
        raise KeyMaterialError('invalid Ed25519 public key blob')
    return blob, b'ssh-ed25519 ' + base64.b64encode(blob) + b'\n'


class Reader:
    def __init__(self, data):
        self.data, self.offset = data, 0

    def take(self, size):
        end = self.offset + size
        if size < 0 or end > len(self.data):
            raise KeyMaterialError('truncated OpenSSH private key')
        result = self.data[self.offset:end]
        self.offset = end
        return result

    def integer(self):
        return struct.unpack('>I', self.take(4))[0]

    def field(self):
        return self.take(self.integer())

    def remaining(self):
        return self.take(len(self.data) - self.offset)


def extract_seed(data):
    """Decode an unencrypted, single-key OpenSSH Ed25519 container.

    This only converts the container. OpenSSH performs key generation and
    public-key derivation. No cryptographic algorithm is implemented here.
    """
    if len(data) > MAX_KEY_FILE:
        raise KeyMaterialError('private key exceeds the supported size')
    lines = data.splitlines()
    if len(lines) < 3 or lines[0] != b'-----BEGIN OPENSSH PRIVATE KEY-----' or lines[-1] != b'-----END OPENSSH PRIVATE KEY-----':
        raise KeyMaterialError('expected an OpenSSH private key')
    try:
        raw = base64.b64decode(b''.join(lines[1:-1]), validate=True)
    except (binascii.Error, ValueError):
        raise KeyMaterialError('invalid private key base64') from None
    reader = Reader(raw)
    if reader.take(15) != b'openssh-key-v1\0':
        raise KeyMaterialError('invalid OpenSSH private key magic')
    if reader.field() != b'none' or reader.field() != b'none' or reader.field() != b'':
        raise KeyMaterialError('host key must be a dedicated unencrypted OpenSSH key')
    if reader.integer() != 1:
        raise KeyMaterialError('expected exactly one OpenSSH host key')
    outer_public = reader.field()
    private = reader.field()
    if reader.remaining():
        raise KeyMaterialError('unexpected bytes after the private key container')
    if not private or len(private) % 8:
        raise KeyMaterialError('invalid OpenSSH private key block size')
    reader = Reader(private)
    if reader.integer() != reader.integer():
        raise KeyMaterialError('OpenSSH private key check values differ')
    if reader.field() != b'ssh-ed25519':
        raise KeyMaterialError('host key must use Ed25519')
    public, expanded = reader.field(), reader.field()
    if len(public) != 32 or len(expanded) != 64 or expanded[32:] != public:
        raise KeyMaterialError('invalid Ed25519 private key fields')
    if outer_public != PUBLIC_PREFIX + public:
        raise KeyMaterialError('OpenSSH public key fields differ')
    reader.field()  # Optional key comment.
    padding = reader.remaining()
    if not 1 <= len(padding) <= 8 or padding != bytes(range(1, len(padding) + 1)):
        raise KeyMaterialError('invalid OpenSSH private key padding')
    return expanded[:32], PUBLIC_PREFIX + public


def host_field(host, port):
    if not host.isascii() or any(c.isspace() or c in '%,[]*?!|#@' for c in host):
        raise KeyMaterialError('host must be a bare IP address or DNS name')
    try:
        ipaddress.ip_address(host)
    except ValueError:
        if len(host) > 253 or not re.fullmatch(r'[A-Za-z0-9](?:[A-Za-z0-9.-]*[A-Za-z0-9])?', host):
            raise KeyMaterialError('host must be a bare IP address or DNS name')
    if not 1 <= port <= 65535:
        raise KeyMaterialError('port must be between 1 and 65535')
    return host if port == 22 else f'[{host}]:{port}'


def write_private(path, data):
    # All outputs use 0600, including public metadata, in a new 0700 directory.
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(descriptor, 'wb') as out:
            out.write(data)
            out.flush()
            os.fsync(out.fileno())
    except BaseException:
        Path(path).unlink(missing_ok=True)
        raise



def prepare(output, authorized, host, port, existing_host=None):
    destination = Path(output)
    endpoint = host_field(host, port)
    _, client_line = public_key(read_bounded(authorized, 1024))
    # Existing directories are never merged or overwritten.
    destination.mkdir(mode=0o700)
    created = []
    try:
        with tempfile.TemporaryDirectory(prefix='.host-', dir=destination) as temporary:
            private = Path(existing_host) if existing_host else Path(temporary) / 'host'
            if existing_host is None:
                subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-C', 'vibra-host', '-f', str(private)],
                               check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            seed, blob = extract_seed(read_bounded(private, MAX_KEY_FILE))
            # Derivation and key validity checks belong to the established tool.
            derived = subprocess.run(['ssh-keygen', '-y', '-P', '', '-f', str(private)],
                                     check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE).stdout
            derived_blob, host_line = public_key(derived)
            if derived_blob != blob:
                raise KeyMaterialError('OpenSSH derived public key does not match the private key container')
            contents = {
                'host.seed': seed,
                'host.pub': host_line,
                'authorized.pub': client_line,
                'known_hosts': endpoint.encode('ascii') + b' ' + host_line,
            }
            for name, data in contents.items():
                path = destination / name
                write_private(path, data)
                created.append(path)
        return destination
    except BaseException:
        for path in reversed(created):
            path.unlink()
        destination.rmdir()
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output-dir', required=True, type=Path,
                        help='new directory, created with mode 0700 and never overwritten')
    parser.add_argument('--authorized-key', required=True, type=Path,
                        help='one existing Ed25519 OpenSSH client public key')
    parser.add_argument('--host', required=True, help='actual guest IP address or DNS name')
    parser.add_argument('--port', default=22, type=int)
    parser.add_argument('--host-key', type=Path,
                        help='reuse an existing dedicated unencrypted Ed25519 OpenSSH host key')
    args = parser.parse_args()
    try:
        destination = prepare(args.output_dir, args.authorized_key, args.host, args.port, args.host_key)
    except (KeyMaterialError, OSError, subprocess.SubprocessError) as error:
        # Never display subprocess output or private key material.
        parser.exit(1, f'Cannot prepare SSH keys ({type(error).__name__}). Existing output directories are refused.\n')
    print(f'Created {destination}/host.seed, host.pub, authorized.pub and known_hosts')
    print('Keep host.seed private. Copy only host.seed and authorized.pub to the guest.')


if __name__ == '__main__':
    main()
