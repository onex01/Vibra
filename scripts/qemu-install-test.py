"""Install from the actual installer ISO, then boot the writable image alone."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def run_guest(work, disk, iso, commands, boot_marker=None, isolated=False):
    backend = 'hubport,id=net0,hubid=0' if isolated else 'user,id=net0,dhcpstart=10.0.2.31'
    serial = work / 'serial.log'
    argv = [os.environ.get('QEMU', 'qemu-system-x86_64'), '-m', '512M', '-M', 'q35',
            '-netdev', backend, '-device', 'e1000,netdev=net0',
            '-display', 'none', '-monitor', 'none', '-serial', 'stdio', '-no-reboot',
            '-drive', f'if=pflash,format=raw,file={ROOT}/OVMF.fd,readonly=on',
            '-drive', f'file={disk},format=raw,if=none,id=dst',
            '-device', 'ide-hd,drive=dst,bus=ide.0,bootindex=2']
    if iso:
        argv += ['-drive', f'file={iso},format=raw,media=cdrom,if=none,id=cd,readonly=on',
                 '-device', 'ide-cd,drive=cd,bus=ide.1,bootindex=1']
    with serial.open('wb') as log, subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=log,
                                                    stderr=log) as guest:
        def wait_for(marker, start=0, timeout=60):
            deadline = time.monotonic() + timeout
            while guest.poll() is None and time.monotonic() < deadline:
                data = serial.read_bytes()[start:]
                if marker in data:
                    return
                if b'KERNEL PANIC' in data or b'install failed:' in data or b'FAILED:' in data:
                    break
                time.sleep(0.1)
            raise RuntimeError(f'missing {marker!r}\n{serial.read_text(errors="replace")[-10000:]}')

        try:
            wait_for(b'vibra:/>')
            if boot_marker:
                wait_for(boot_marker, timeout=2)
            time.sleep(0.5)
            for command, expected in commands:
                pos = serial.stat().st_size
                for c in (command + '\r').encode():
                    guest.stdin.write(bytes([c]))
                    guest.stdin.flush()
                    time.sleep(0.035)
                wait_for(expected.encode(), pos, 240 if command.startswith('install ') else 10)
                print(command, expected, flush=True)
        finally:
            guest.terminate()
            guest.wait(timeout=10)


def test():
    with tempfile.TemporaryDirectory() as temp:
        work = Path(temp)
        disk, iso = work / 'existing.img', work / 'installer.iso'
        mib = 1 << 20
        esp = work / 'esp.img'
        with disk.open('xb') as image:
            image.truncate(274 * mib)
        layout = (b'label: gpt\nunit: sectors\n\nstart=2048, size=524288, type=U\n'
                  b'start=526336, size=32768, type=L\n')
        subprocess.run(['sfdisk', disk], input=layout, check=True, stdout=subprocess.DEVNULL)
        with esp.open('xb') as image:
            image.truncate(256 * mib)
        subprocess.run(['mkfs.fat', '-F', '32', '-s', '4', '-i', 'AC121234', '-n', 'TESTESP', esp], check=True)
        subprocess.run(['mcopy', '-i', esp, '-', '::/KEEP.TXT'], input=b'preserve me', check=True)
        fixtures = {
            'NETWORK.TXT': b'mode=static\naddress=10.0.2.24/24\ngateway=10.0.2.2\ndns=10.0.2.3\n',
            'BADNET.TXT': b'mode=static\naddress=10.0.2.24/24\ngateway=10.9.9.1\ndns=10.0.2.3\n',
            'NETLOG.TXT': b'enabled=false\ndestination=192.0.2.1\nport=5599\n',
            'SSHD.TXT': b'host_seed=/etc/ssh/host.seed\nauthorized_keys=/etc/ssh/authorized_keys\nport=2222\n',
            'FSTAB.TXT': b'none /mnt/scratch ramfs\n',
            'PASSWD.TXT': b'root:x:0:0:root:/home/root:/bin/sh\nuser:x:1000:1000:configured-user:/tmp:/bin/sh\n',
        }
        for name, content in fixtures.items():
            subprocess.run(['mcopy', '-i', esp, '-', '::/' + name], input=content, check=True)
        with disk.open('r+b') as image, esp.open('rb') as src:
            image.seek(mib)
            shutil.copyfileobj(src, image)
            image.write(b'other partition canary')
            image.seek(0)
            prefix = image.read(mib)
            image.seek(257 * mib)
            suffix = image.read()
        elf = ROOT / 'target/x86_64-unknown-none/release/vibra'
        subprocess.run(['bash', ROOT / 'scripts/build-install-iso.sh', iso], check=True,
                       env=dict(os.environ, KERNEL_ELF=str(elf)))
        run_guest(work, disk, iso, [
            ('mount /src iso9660 sr0', 'OK (iso9660, ro)'),
            ('mount /dst fat32 sda1 rw', 'OK (fat32, rw)'),
            ('df', 'Block devices:'),
            ('hostname first', 'Hostname set to: first'),
            ('hostname -invalid', 'hostname: expected one ASCII label'),
            ('config network static 10.0.2.24/24 10.0.2.2', 'Selected network static'),
            ('config network static 10.0.2.0/24 10.0.2.2', 'config failed: Invalid path'),
            ('config apply', 'Network active 10.0.2.24'),
            ('cp /dst/BADNET.TXT /etc/network.conf', 'Copied:'),
            ('config check', 'config failed: Invalid path'),
            ('config apply', 'config failed: Invalid path'),
            ('ifconfig', '10.0.2.24'),
            ('cp /dst/NETWORK.TXT /etc/network.conf', 'Copied:'),
            ('cp /dst/NETLOG.TXT /etc/netlog.conf', 'Copied:'),
            ('cp /dst/SSHD.TXT /etc/sshd.conf', 'Copied:'),
            ('cp /dst/FSTAB.TXT /etc/fstab', 'Copied:'),
            ('cp /dst/PASSWD.TXT /etc/passwd', 'Copied:'),
            ('config check', 'Configuration valid'),
            ('config apply', 'Network active 10.0.2.24'),
            ('netlog apply', 'Network log disabled'),
            ('config users', 'Applied 2 account metadata entries'),
            ('sshd', 'SSH refused'),
            ('install /src /dst', 'UEFI installation verified on /dst (AC121234)'),
            ('fsck /dst', 'Unreferenced clusters=0'),
            ('umount /dst', 'Unmounted /dst')])

        def read_file(name):
            return subprocess.check_output(['mtype', '-i', esp, '::/' + name])

        def verify():
            with disk.open('rb') as image, esp.open('wb') as out:
                assert image.read(mib) == prefix
                for _ in range(256):
                    out.write(image.read(mib))
                assert image.read() == suffix
            subprocess.run(['fsck.fat', '-n', esp], check=True)
            assert read_file('KEEP.TXT') == b'preserve me'
            assert read_file('kernel.elf') == elf.read_bytes()
            assert read_file('EFI/BOOT/BOOTX64.EFI') == (ROOT / 'limine-bin/BOOTX64.EFI').read_bytes()

        verify()
        run_guest(work, disk, None, [
            ('config', 'hostname=first dns=10.0.2.3 network=static 10.0.2.24/24 10.0.2.2'),
            ('ifconfig', '10.0.2.24'),
            ('cat /etc/netlog.conf', 'port=5599'),
            ('cat /etc/sshd.conf', 'port=2222'),
            ('cat /etc/passwd', 'configured-user:/tmp'),
            ('mkdir /mnt/scratch', 'Created: /mnt/scratch'),
            ('config mounts', 'Applied 1 mount entries'),
            ('touch /mnt/scratch/live', 'Created:'),
            ('cat /proc/mounts', '/mnt/scratch ramfs rw'),
            ('umount /mnt/scratch', 'Unmounted /mnt/scratch'),
            ('netlog status', 'Network log disabled'),
            ('ping 10.0.2.2 1', 'PING sent=1 received=1 lost=0'),
            ('mount /dst fat32 sda1 rw', 'OK (fat32, rw)'),
            ('hostname second', 'Hostname set to: second'),
            ('config network dhcp', 'Selected network dhcp'),
            ('config dns 10.0.2.2', 'DNS server set to 10.0.2.2'),
            ('config save /dst', 'Settings saved and verified'),
            ('config reset', 'Settings reset in RAM'),
            ('config reload /dst', 'Settings loaded'),
            ('config', 'hostname=second dns=10.0.2.2 network=dhcp'),
            ('umount /dst', 'Unmounted /dst')], b'[CONFIG] Settings restored')
        verify()
        run_guest(work, disk, None, [
            ('config', 'hostname=second dns=10.0.2.2 network=dhcp'),
            ('ifconfig', 'DHCP lease remaining'),
            ('ping 10.0.2.2 1', 'PING sent=1 received=1 lost=0')], b'[CONFIG] Network dhcp active 10.0.2.31')
        # The saved DHCP profile must still reach the shell on a silent LAN.
        verify()
        saved = read_file('VIBRA.CFG')
        assert saved.startswith(b'VIBRA3 AC121234\n')
        for path in ('/etc/hostname', '/etc/network.conf', '/etc/netlog.conf', '/etc/sshd.conf', '/etc/fstab', '/etc/passwd'):
            assert f'file={path} bytes='.encode() in saved
        run_guest(work, disk, None, [
            ('config', 'hostname=second dns=10.0.2.2 network=dhcp'),
            ('ifconfig', '0.0.0.0'),
            ('config network default', 'Selected network default'),
            ('config apply', 'Network active 10.0.2.15')],
            b'[CONFIG] Network setup failed Timeout', isolated=True)
        verify()
        assert read_file('VIBRA.CFG') == saved
        subprocess.run(['mcopy', '-o', '-i', f'{disk}@@{mib}', '-', '::/VIBRA.CFG'],
                       input=b'damaged', check=True)
        run_guest(work, disk, None, [('config', 'hostname=vibra dns=10.0.2.3 network=default')], b'[CONFIG] Using defaults')
        verify()
        assert read_file('VIBRA.CFG') == b'damaged'
        print('UEFI install, GPT, static, DHCP, silent LAN and damaged settings fallback OK')


if __name__ == '__main__':
    test()
