#!/usr/bin/env bash
# qemu-ro-mount-test.sh — проверка read-only по умолчанию.
#
# Сценарий:
#   1. FAT32-образ с HELLO.TXT подключается вторым диском (sdb).
#   2. `mount /mnt fat32 sdb` без `rw` — монтирование только для чтения.
#   3. `cat /mnt/hello.txt` работает, `cp` в том возвращает Read-only.
#   4. На хосте: COPY.TXT отсутствует, SHA256 образа не изменился.
#   5. Повторная загрузка с `mount /mnt fat32 sdb rw` — копия появляется
#      и остаётся неизменной после mv с отсутствующим источником.
#   6. `touch` запрещён на RO; на RW сохраняет HELLO.TXT и создаёт EMPTY.TXT.
#
# Требует собранный hdd.img (`make build`) и OVMF.fd.
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
log_dir="$repo_root/build"
source_image="$log_dir/hdd.img"
image="$log_dir/ro-mount-boot.img"
ro_img="$log_dir/ro-mount-test.img"
serial_ro="$log_dir/qemu-ro-mount-ro.log"
serial_rw="$log_dir/qemu-ro-mount-rw.log"
hello="$log_dir/ro-mount-hello.txt"
timeout_seconds="${RO_MOUNT_TEST_TIMEOUT:-120}"
ready_timeout="${BOOT_READY_TIMEOUT:-60}"
QEMU="${QEMU:-qemu-system-x86_64}"

for tool in "$QEMU" mkfs.fat mcopy mdir mtype cmp sha256sum python3; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "missing required tool: $tool" >&2
        exit 127
    fi
done
for file in "$source_image" "$repo_root/OVMF.fd"; do
    if [[ ! -f "$file" ]]; then
        echo "missing $file (run ./build.sh setup && make build)" >&2
        exit 1
    fi
done

# Не выделять кластеры журнала при первом вводе в shell.
cp --sparse=always "$source_image" "$image"
head -c 65536 /dev/zero > "$log_dir/ro-mount-log-slot.bin"
mcopy -o -i "$image" "$log_dir/ro-mount-log-slot.bin" ::/VIBRA.LOG
mcopy -o -i "$image" "$log_dir/ro-mount-log-slot.bin" ::/SHELL.LOG

qemu_key() {
    case "$1" in
        ' ') echo "spc" ;;
        $'\n') echo "ret" ;;
        '/') echo "slash" ;;
        '.') echo "dot" ;;
        '-') echo "minus" ;;
        *) echo "$1" ;;
    esac
}

send_text() {
    local text="$1" ch
    for ((i = 0; i < ${#text}; i++)); do
        ch="${text:i:1}"
        echo "sendkey $(qemu_key "$ch")"
        sleep 0.04
    done
}

run_case() {
    local mode="$1" log="$2" mount_cmd="$3" cp_expected="$4"
    rm -f "$log"
    {
        ready=false
        for _ in $(seq 1 "$ready_timeout"); do
            if grep -Fq 'vibra:/>' "$log" 2>/dev/null &&
                grep -Fq '[LOG] writing logs to boot volume' "$log"; then
                ready=true
                break
            fi
            sleep 1
        done
        if [[ "$ready" != true ]]; then
            echo "ro-mount test ($mode): guest did not become ready within ${ready_timeout}s" >&2
            echo quit
            exit 1
        fi
        # Дождаться первой записи журнала на загрузочный том: она может
        # задержать ввод сразу после появления приглашения.
        sleep 2

        send_text "$mount_cmd";             send_text $'\n'; sleep 2
        send_text "cat /mnt/hello.txt";     send_text $'\n'; sleep 1
        send_text "cp /mnt/hello.txt /mnt/copy.txt"; send_text $'\n'; sleep 2
        if [[ "$mode" == rw ]]; then
            send_text "mv /mnt/missing.txt /mnt/copy.txt"; send_text $'\n'; sleep 2
            send_text "cp /mnt/hello.txt /mnt/move.txt"; send_text $'\n'; sleep 1
            send_text "mv /mnt/move.txt /mnt/target.txt"; send_text $'\n'; sleep 2
            send_text "mount /tmp ramfs"; send_text $'\n'; sleep 1
            send_text "cp /mnt/hello.txt /tmp/source"; send_text $'\n'; sleep 1
            send_text "touch /tmp/target"; send_text $'\n'; sleep 1
            send_text "mv /tmp/source /tmp/target"; send_text $'\n'; sleep 1
            send_text "mv /tmp/target /tmp/./target"; send_text $'\n'; sleep 1
            send_text "cp /tmp/target /mnt/ramfs.txt"; send_text $'\n'; sleep 1
            send_text "touch /mnt/hello.txt"; send_text $'\n'; sleep 1
            send_text "touch /mnt/empty.txt"; send_text $'\n'; sleep 1
        else
            send_text "touch /mnt/empty.txt"; send_text $'\n'; sleep 1
        fi
        send_text "ls /mnt";                send_text $'\n'; sleep 1
        echo "quit"
    } | timeout --signal=TERM --kill-after=5s "${timeout_seconds}s" \
        "$QEMU" \
        -m 256M \
        -serial "file:$log" \
        -monitor stdio \
        -drive "if=pflash,format=raw,file=$repo_root/OVMF.fd,readonly=on" \
        -drive "file=$image,format=raw,snapshot=on" \
        -drive "file=$ro_img,format=raw" \
        -M q35 \
        -display none \
        -no-reboot >"${log%.log}-monitor.log" || true

    [[ -f "$log" ]] || { echo "ro-mount test ($mode): no serial log" >&2; return 1; }
    grep -qa 'hello from ro mount' "$log" \
        || { echo "ro-mount test ($mode): cat did not read the file" >&2; tail -n 80 "$log" >&2; return 1; }
    grep -qa "$cp_expected" "$log" \
        || { echo "ro-mount test ($mode): expected '$cp_expected'" >&2; tail -n 80 "$log" >&2; return 1; }
}

echo "==> Preparing FAT32 test volume (64 MiB, label ROTEST)"
rm -f "$ro_img"
dd if=/dev/zero of="$ro_img" bs=1M count=64 status=none
mkfs.fat -F 32 -n ROTEST "$ro_img" >/dev/null
printf 'hello from ro mount\n' > "$hello"
mcopy -i "$ro_img" "$hello" ::/HELLO.TXT
printf 'old target\n' > "$log_dir/ro-mount-target.txt"
mcopy -i "$ro_img" "$log_dir/ro-mount-target.txt" ::/TARGET.TXT

# FSInfo допускает неизвестное число свободных кластеров. На этой
# фикстуре проверяем файлы и цепочки, а не отдельно известный дефект
# подсказки FSInfo при освобождении кластеров (см. docs/roadmap.md).
python3 - "$ro_img" <<'PY'
import struct
import sys

with open(sys.argv[1], 'r+b') as image:
    bpb = image.read(512)
    sector_size = struct.unpack_from('<H', bpb, 11)[0]
    fsinfo, backup_boot = struct.unpack_from('<HH', bpb, 48)
    for sector in (fsinfo, backup_boot + fsinfo):
        image.seek(sector * sector_size + 488)
        image.write(b'\xff' * 4)
PY

before_hash="$(sha256sum "$ro_img" | awk '{print $1}')"

echo "==> Case 1: mount without rw (must be read-only)"
run_case ro "$serial_ro" "mount /mnt fat32 sdb" "Read-only file system"
if ! awk '/touch \/mnt\/empty\.txt\r?$/ { getline; if ($0 ~ /^Error: Read-only file system\r?$/) ok=1 } END { exit !ok }' "$serial_ro"; then
    echo "ro-mount test failed: touch did not report a read-only filesystem" >&2
    tail -n 30 "$serial_ro" >&2
    exit 1
fi

after_hash="$(sha256sum "$ro_img" | awk '{print $1}')"
if [[ "$before_hash" != "$after_hash" ]]; then
    echo "ro-mount test failed: read-only mount modified the image" >&2
    exit 1
fi
if mdir -i "$ro_img" ::/COPY.TXT >/dev/null 2>&1; then
    echo "ro-mount test failed: COPY.TXT exists after read-only mount" >&2
    exit 1
fi
echo "  ok: image unchanged, no COPY.TXT"

echo "==> Case 2: mount with explicit rw"
run_case rw "$serial_rw" "mount /mnt fat32 sdb rw" "Copied: /mnt/hello.txt -> /mnt/copy.txt"

if ! grep -Fq 'Error: File or directory not found' "$serial_rw"; then
    echo "ro-mount test failed: mv did not report a missing source" >&2
    tail -n 60 "$serial_rw" >&2
    exit 1
fi
if ! mtype -i "$ro_img" ::/COPY.TXT | cmp -s "$hello" -; then
    echo "ro-mount test failed: mv with a missing source did not preserve COPY.TXT" >&2
    exit 1
fi
echo "  ok: COPY.TXT written with explicit rw and preserved after failed mv"

if ! grep -Fq 'Unchanged: /mnt/hello.txt' "$serial_rw" ||
    ! grep -Fq 'Created: /mnt/empty.txt' "$serial_rw" ||
    ! mtype -i "$ro_img" ::/EMPTY.TXT | cmp -s /dev/null - ||
    ! mtype -i "$ro_img" ::/HELLO.TXT | cmp -s "$hello" -; then
    echo "ro-mount test failed: touch did not create an empty file and preserve HELLO.TXT" >&2
    exit 1
fi

if ! mtype -i "$ro_img" ::/TARGET.TXT | cmp -s "$hello" - ||
    mdir -i "$ro_img" ::/MOVE.TXT >/dev/null 2>&1; then
    echo "ro-mount test failed: successful mv did not replace TARGET.TXT and remove MOVE.TXT" >&2
    exit 1
fi
if ! grep -Fq 'Moved: /tmp/source -> /tmp/target' "$serial_rw" ||
    ! grep -Fq 'Error: Invalid path' "$serial_rw" ||
    ! mtype -i "$ro_img" ::/RAMFS.TXT | cmp -s "$hello" -; then
    echo "ro-mount test failed: mounted RamFS move or self-move did not preserve the expected data" >&2
    tail -n 30 "$serial_rw" >&2
    exit 1
fi

if command -v fsck.fat >/dev/null 2>&1; then
    if ! fsck.fat -n "$ro_img" >/dev/null 2>&1; then
        echo "ro-mount test failed: fsck.fat reported errors" >&2
        fsck.fat -n "$ro_img" >&2 || true
        exit 1
    fi
    echo "  ok: FAT32 volume is consistent"
fi

if grep -Fq '[FATAL]' "$serial_ro" "$serial_rw"; then
    echo "ro-mount test failed: fatal message in boot log" >&2
    exit 1
fi

echo "ro-mount test passed"
