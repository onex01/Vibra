#!/usr/bin/env bash
# qemu-boot-log-test.sh — end-to-end проверка записи boot-лога на носитель.
#
# Что проверяется:
#   1. xHCI перечисляет USB mass storage (`usb-storage` в QEMU).
#   2. BOT/SCSI: INQUIRY, READ CAPACITY, READ(10), WRITE(10).
#   3. FAT32 RW: файл /VIBRA.LOG на разделе с меткой VIBRALOG.
#   4. Содержимое, сохранение префиксов обоих журналов и полный flush при reboot.
#
# Диск-приёмник — «superfloppy» FAT32 (без таблицы разделов): так его можно
# читать хостовыми mtools без вычисления offset'а раздела.
#
# Требования: qemu-system-x86_64, mtools, dosfstools.
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
qemu="${QEMU:-qemu-system-x86_64}"
timeout_seconds="${BOOT_LOG_TEST_TIMEOUT:-120}"
ready_timeout="${BOOT_READY_TIMEOUT:-60}"
# Маркер инкрементальной записи: печатается уже после загрузки, из shell.
# Только «нешафтовые» символы: `sendkey` в QEMU при повторных `shift-x`
# оставляет Shift зажатым, и верхний регистр/`-` ломают ввод.
marker="vibra-incremental-ok"
mode="${VIBRALOG_TEST_MODE:-normal}"
case "$mode" in normal|ro-boot|ro-shell) ;; *) exit 2 ;; esac
transport="${VIBRALOG_TEST_TRANSPORT:-usb}"
case "$transport" in usb|sata|nvme) ;; *) exit 2 ;; esac
suffix="${mode/#normal/}"
suffix="${suffix:+-$suffix}"
[[ $transport == usb ]] || suffix="$suffix-$transport"

log_dir="$repo_root/build"
log_file="$log_dir/qemu-boot-log-test$suffix.log"
serial_ready="$log_dir/qemu-boot-log-serial$suffix.txt"
disk="$log_dir/boot-log-disk$suffix.img"
content="$log_dir/boot-log-content$suffix.txt"
stderr="$log_dir/qemu-boot-log-stderr$suffix.log"
report="$log_dir/boot-log-test$suffix-status.txt"
: > "$report"
base="$repo_root/build/hdd.img"

for tool in "$qemu" mkfs.fat fsck.fat mcopy mtype mattrib mdir cmp dd awk; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "missing required tool: $tool" >&2
        exit 127
    fi
done

if [[ ! -f "$repo_root/OVMF.fd" || ! -f "$base" ]]; then
    echo "missing boot artifacts; run ./build.sh setup && make build first" >&2
    exit 1
fi

echo "==> Enabling log=vibralog on a disposable boot disk"
hdd=$(mktemp "$log_dir/boot-log-XXXXXX.img")
trap 'status=$?; printf "%s: exit %s\n" "$mode" "$status" > "$report"; rm -f "$hdd"' EXIT
cp --sparse=always "$base" "$hdd"
sed -e '/^[[:space:]]*cmdline:/d' -e '/kernel_path:/a\    cmdline: log=vibralog' \
    "$repo_root/limine.conf" | mcopy -o -i "$hdd" - ::/limine/limine.conf

echo "==> Preparing VIBRALOG disk (64 MiB, superfloppy FAT32)"
rm -f "$disk"
dd if=/dev/zero of="$disk" bs=1M count=64 status=none
mkfs.fat -F 32 -n VIBRALOG "$disk" >/dev/null
canary="do not overwrite the FAT read-only file ($mode)"
protected=""
case "$mode" in
    ro-boot) protected=VIBRA.LOG ;;
    ro-shell) protected=SHELL.LOG ;;
esac
if [[ -n "$protected" ]]; then
    printf '%s\n' "$canary" | mcopy -i "$disk" - "::/$protected"
    mattrib -i "$disk" +r "::/$protected"
    attrs_before="$(mattrib -i "$disk" "::/$protected")"
fi
printf 'unrelated FAT canary\n' | mcopy -i "$disk" - ::/KEEP.TXT
payload="$log_dir/boot-log-payload$suffix.txt"
if [[ "$mode" == normal ]]; then
    # One command emits several 4 KiB chunks without yielding to shell idle.
    awk 'BEGIN {
        print "vibra-payload-start"
        for (i = 1; i <= 256; i++) printf "flush record %04d: abcdefghijklmnopqrstuvwxyz\n", i
        print "vibra-payload-end"
    }' > "$payload"
    # Keep the read source separate from the exclusively leased log sink.
    mcopy -o -i "$hdd" "$payload" ::/PAYLOAD.TXT
fi
if [[ "$mode" == ro-boot ]]; then
    cp --sparse=always "$disk" "$disk.before"
fi
# Файл /VIBRA.LOG НЕ создаём: проверяем, что ядро само создаёт его
# (`Fat32Fs::create` + `alloc_cluster`) и публикует реальный размер.
mdir -i "$disk" ::/

qemu_key() {
    case "$1" in
        ' ') echo "spc" ;;
        $'\n') echo "ret" ;;
        '-') echo "minus" ;;
        '.') echo "dot" ;;
        '/') echo "slash" ;;
        # Верхний регистр требует shift: иначе sendkey молча теряет символ.
        [A-Z]) printf 'shift-%s\n' "${1,,}" ;;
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

case "$transport" in
    usb) sink_args=(-device nec-usb-xhci,id=xhci -device usb-storage,drive=logdisk,bus=xhci.0,port=1) ;;
    sata) sink_args=(-device ide-hd,drive=logdisk,bus=ide.1) ;;
    nvme) sink_args=(-device nvme,drive=logdisk,serial=LOGTEST) ;;
esac

boot_guest() {
local marker="$1" action="$2"
local hotplug_args=() log_drive=(-drive "if=none,id=logdisk,file=$disk,format=raw") log_sink=("${sink_args[@]}")
if [[ "$transport/$mode/$action" == usb/normal/quit ]]; then
    # Change topology without replacing the selected VIBRALOG registration.
    # Use a separate blank, read-only image so the test cannot alter it.
    local extra="$log_dir/boot-log-hotplug.img"
    truncate -s 0 "$extra"
    truncate -s 16M "$extra"
    hotplug_args=(-drive "if=none,id=log_extra,file=$extra,format=raw,readonly=on")
fi
if [[ "$action" == replug ]]; then
    # Unlike a legacy -drive, this node survives removal of the USB device.
    log_drive=(-blockdev "driver=raw,node-name=logdisk,file.driver=file,file.filename=$disk")
    log_sink=(-device nec-usb-xhci,id=xhci -device usb-storage,drive=logdisk,bus=xhci.0,port=1,id=log_usb)
fi
echo "==> Running QEMU with $transport storage (${timeout_seconds}s)"
rm -f "$log_file" "$serial_ready"

{
    # Ждём приглашение shell: до него на диск ушла только «шапка» boot-лога.
    for _ in $(seq 1 "$ready_timeout"); do
        if grep -qa 'vibra:/>' "$log_file" 2>/dev/null; then
            break
        fi
        sleep 1
    done

    # Команда печатает в serial → кольцо → idle-цикл shell (раз в секунду)
    # дописывает хвост в /VIBRA.LOG. Так проверяется инкрементальная запись,
    # а не только разовый сброс накопленного лога при attach.
    send_text "echo $marker"
    send_text $'\n'
    sleep 3
    if (( ${#hotplug_args[@]} )); then
        send_text 'sync'; send_text $'\n'; sleep 1
        echo 'device_add usb-storage,bus=xhci.0,port=2,drive=log_extra,id=log_extra_usb'
        sleep 3
        send_text 'echo vibra-extra-attached'; send_text $'\n'
        send_text 'sync'; send_text $'\n'; sleep 1
        echo 'device_del log_extra_usb'
        sleep 3
        send_text 'echo vibra-extra-detached'; send_text $'\n'
        send_text 'sync'; send_text $'\n'; sleep 1
    fi
    send_text 'mount /dev/sdb /mnt rw'
    send_text $'\n'
    sleep 1
    send_text 'mount /dev/sdb /mnt ro'
    send_text $'\n'
    sleep 1
    if [[ "$action" == replug ]]; then
        send_text 'sync'; send_text $'\n'; sleep 1
        echo 'device_del log_usb'
        for _ in $(seq 1 "$ready_timeout"); do
            grep -Fq 'block devices refreshed (-1, +0)' "$log_file" && break
            sleep 1
        done
        echo 'device_add usb-storage,drive=logdisk,bus=xhci.0,port=1,id=log_usb_back'
        for _ in $(seq 1 "$ready_timeout"); do
            grep -Fq 'block devices refreshed (-0, +1)' "$log_file" && break
            sleep 1
        done
        send_text 'log attach'; send_text $'\n'; sleep 1
        send_text 'echo vibra-after-usb-replug'; send_text $'\n'; sleep 1
    fi
    if [[ "$action" == reboot ]]; then
        send_text 'mount /dev/sda /mnt ro'; send_text $'\n'; sleep 1
        send_text 'cat /mnt/payload.txt'
        send_text $'\n'
        # Type reboot before the idle checkpoint can run after cat.
    fi
    # Guest ACPI shutdown, not monitor quit: killing between allocating a
    # FAT cluster and publishing/linking it can leave an orphan, independently
    # of the ReadOnly policy under test. Timeout still bounds guest failure.
    if [[ "$action" == replug ]]; then
        send_text 'quit -f'
    elif [[ "$mode" != normal ]]; then
        # The protected sink intentionally cannot be fully flushed.
        send_text "$action -f"
    else
        send_text "$action"
    fi
    send_text $'\n'
} | timeout --signal=TERM --kill-after=5s "${timeout_seconds}s" "$qemu" \
    -m 256M -serial "file:$log_file" -monitor stdio -display none \
    -drive if=pflash,format=raw,file="$repo_root/OVMF.fd",readonly=on \
    -drive file="$hdd",format=raw -M q35 -no-reboot \
    "${log_drive[@]}" "${log_sink[@]}" "${hotplug_args[@]}" \
    >/dev/null 2>"$stderr" || {
        cat "$stderr" >&2
        echo "boot-log-test: QEMU failed or timed out" >&2
        exit 1
    }
}

boot_guest "$marker" quit

if [[ -s "$stderr" ]]; then
    echo "  qemu stderr:"
    sed 's/^/    /' "$stderr"
fi

echo "==> Reading back /VIBRA.LOG"
mtype -i "$disk" ::/VIBRA.LOG > "$content" 2>/dev/null || true

fail=0
check() {
    local pattern="$1" description="$2"
    if grep -q -- "$pattern" "$content"; then
        echo "  ok: $description"
    else
        echo "  FAIL: $description (no '$pattern' in $content)" >&2
        fail=1
    fi
}

if [[ "$mode" != ro-boot ]]; then
    check '\[BOOT\] Step 1' 'boot log starts at Step 1'
    if [[ $transport == usb ]]; then
        check '\[xHCI\].*mass storage ready' 'xHCI configured bulk endpoints'
        check '\[USB-STORAGE\].*sectors' 'SCSI READ CAPACITY answered'
    fi
    check '\[LOG\] writing logs to VIBRALOG' 'log sink attached to VIBRALOG (not the boot volume)'
    check '\[BOOT\] Step 9' 'log covers filesystem init'
    check "$marker" 'log grew after boot (incremental flush)'
    if [[ "$mode" == ro-shell ]]; then
        check '/SHELL.LOG: unavailable' 'read-only shell log was not attached'
    fi
else
    grep -Fq '[LOG] RAM only: cannot prepare /VIBRA.LOG' "$log_file"
    ! grep -Fq '[LOG] writing logs to VIBRALOG' "$log_file" || exit 1
    cmp "$disk" "$disk.before"
fi
if [[ -n "$protected" ]]; then
    cmp <(printf '%s\n' "$canary") <(mtype -i "$disk" "::/$protected")
    [[ "$(mattrib -i "$disk" "::/$protected")" == "$attrs_before" ]]
fi
cmp <(printf 'unrelated FAT canary\n') <(mtype -i "$disk" ::/KEEP.TXT)
if [[ "$mode" == ro-boot ]]; then
    grep -Fq 'FAILED: Read-only file system' "$log_file"
    grep -Fq 'OK (fat32, ro)' "$log_file"
else
    [[ $(grep -Fc 'FAILED: Resource busy' "$log_file") == 2 ]]
fi
grep -Fq 'Shutting down...' "$log_file"
! grep -Eq 'KERNEL PANIC|\[FATAL\]' "$log_file" || exit 1

# Ядро само создаёт файл: на образе он должен быть ненулевым.
if mdir -i "$disk" ::/VIBRA.LOG >/dev/null 2>&1; then
    echo "  ok: /VIBRA.LOG exists on the volume"
else
    echo "  FAIL: /VIBRA.LOG missing on the volume" >&2
    fail=1
fi

if command -v fsck.fat >/dev/null 2>&1; then
    if fsck.fat -n "$disk" >/dev/null 2>&1; then
        echo "  ok: FAT32 volume is consistent (fsck.fat)"
    else
        echo "  FAIL: fsck.fat reported errors" >&2
        fsck.fat -n "$disk" >&2 || true
        fail=1
    fi
fi

if [[ -f "$log_file" ]]; then
    cp "$log_file" "$serial_ready"
fi

if [[ "$fail" -ne 0 ]]; then
    echo >&2
    echo "--- log tail ---" >&2
    tail -40 "$content" >&2 || true
    exit 1
fi

if [[ "$mode" == normal ]]; then
    once() {
        # VIBRA.LOG may have a prompt prefix and SHELL.LOG records the command
        # echo too. Count only the output line, not the command that printed it.
        local count
        count=$(tr -d '\r' < "$2" | grep -Ecx "(vibra:/> )?$1" || true)
        if [[ "$count" != 1 ]]; then
            echo "expected exactly one output marker '$1' in $2; got $count" >&2
            exit 1
        fi
    }
    for name in VIBRA SHELL; do
        mtype -i "$disk" "::/$name.LOG" > "$disk.$name.before"
        grep -Fq 'Shutting down...' "$disk.$name.before"
        once "$marker" "$disk.$name.before"
        if [[ "$transport" == usb ]]; then
            once vibra-extra-attached "$disk.$name.before"
            once vibra-extra-detached "$disk.$name.before"
        fi
    done
    if [[ "$transport" == usb ]]; then
        grep -Fq '[USB] hotplug: block devices refreshed (-0, +1)' "$log_file"
        grep -Fq '[USB] hotplug: block devices refreshed (-1, +0)' "$log_file"
        [[ $(grep -Fc 'sync: done' "$log_file") == 3 ]]
    fi
    second_marker="vibra-after-reboot"
    boot_guest "$second_marker" reboot
    for name in VIBRA SHELL; do
        mtype -i "$disk" "::/$name.LOG" > "$disk.$name.after"
        cmp -n "$(stat -c%s "$disk.$name.before")" "$disk.$name.before" "$disk.$name.after"
        tail -c "+$(( $(stat -c%s "$disk.$name.before") + 1 ))" "$disk.$name.after" > "$disk.$name.appended"
        once "$second_marker" "$disk.$name.appended"
        grep -Fq 'Rebooting...' "$disk.$name.appended"
        tr -d '\r' < "$disk.$name.appended" |
            sed -n '/vibra-payload-start$/,/^vibra-payload-end$/p' |
            sed '1s/^.*vibra-payload-start$/vibra-payload-start/' |
            cmp "$payload" -
    done
    fsck.fat -n "$disk"
    if [[ "$transport" == usb ]]; then
        replug_marker=vibra-before-usb-replug
        boot_guest "$replug_marker" replug
        grep -Fq 'RAM only: cannot restore log position on a new VIBRALOG registration' "$log_file"
        once vibra-after-usb-replug "$log_file"
        for name in VIBRA SHELL; do
            mtype -i "$disk" "::/$name.LOG" > "$disk.$name.replug"
            cmp -n "$(stat -c%s "$disk.$name.after")" "$disk.$name.after" "$disk.$name.replug"
            once "$replug_marker" "$disk.$name.replug"
            if grep -Fq 'vibra-after-usb-replug' "$disk.$name.replug"; then
                echo "log unexpectedly resumed on a new USB registration: $name.LOG" >&2
                exit 1
            fi
        done
        fsck.fat -n "$disk"
    fi
fi

echo "==> Boot log test passed ($mode, $(stat -c%s "$content") bytes in /VIBRA.LOG)"
