#!/usr/bin/env bash
# Проверяет ввод с клавиатуры в QEMU через monitor `sendkey`:
#   1) PS/2 (i8042) — polling fallback и IRQ1;
#   2) USB HID boot keyboard поверх xHCI.
#
# Требует собранный образ: ./build.sh debug (или make build).
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
log_dir="$repo_root/build"
image="$log_dir/hdd.img"
timeout_seconds="${KEYBOARD_TEST_TIMEOUT:-90}"
ready_timeout="${BOOT_READY_TIMEOUT:-60}"
qemu="${QEMU:-qemu-system-x86_64}"

if [[ ! -f "$image" ]]; then
    echo "missing $image; run 'make build' first" >&2
    exit 1
fi

if [[ ! -f "$repo_root/OVMF.fd" ]]; then
    echo "missing OVMF.fd; run ./build.sh setup" >&2
    exit 1
fi

qemu_key() {
    case "$1" in
        ' ') echo "spc" ;;
        $'\n') echo "ret" ;;
        '-') echo "minus" ;;
        '{') echo "shift-bracket_left" ;;
        '}') echo "shift-bracket_right" ;;
        '.') echo "dot" ;;
        '/') echo "slash" ;;
        # Заглавные буквы — через shift. Раньше QEMU-тесты обходили их
        # стороной, и залипание Shift (break-код 0xAA отбрасывался как
        # «self-test OK») оставалось незамеченным.
        [A-Z]) printf 'shift-%s\n' "$(printf '%s' "$1" | tr 'A-Z' 'a-z')" ;;
        *) echo "$1" ;;
    esac
}

# Отправляет строку в QEMU monitor (по одному sendkey на символ).
send_text() {
    local text="$1"
    local ch
    for ((i = 0; i < ${#text}; i++)); do
        ch="${text:i:1}"
        echo "sendkey $(qemu_key "$ch") 35"
        sleep 0.07
    done
}

run_case() {
    local name="$1"
    shift
    local serial_log="$log_dir/keyboard-$name.log"
    local qemu_args=("$@")

    echo "== keyboard case: $name =="
    rm -f "$serial_log"

    {
        # Ждём приглашение shell в serial-логе (boot занимает ~10-30 c).
        for _ in $(seq 1 "$ready_timeout"); do
            if grep -q 'vibra:/>' "$serial_log" 2>/dev/null; then
                break
            fi
            sleep 1
        done

        send_text "echo kbd-ok"
        send_text $'\n'
        sleep 1
        # Регрессия Shift — только PS/2: QEMU отдаёт usb-kbd события через
        # hid_keyboard_process_keycode, который не переносит модификатор в
        # отчёт, поэтому shift-m приходит как обычная 'm'. На реальном
        # USB-HID модификатор приходит в report[0], и драйвер его разбирает.
        if [[ "$name" == "ps2" ]]; then
            send_text "echo MiXeD"
            send_text $'\n'
            sleep 1
        fi
        send_text "diag keyboard"
        send_text $'\n'
        sleep 0.5
        if [[ "$name" == usb ]]; then
            for shortcut in c z; do
                send_text 'run -e while 1 { }'
                send_text $'\n'
                sleep 0.5
                send_text "echo deferred-$shortcut"
                echo "sendkey ctrl-$shortcut 80"
                sleep 0.5
                send_text $'\n'
                sleep 0.5
            done
        fi
        sleep 3
        echo "quit"
    } | timeout --signal=TERM --kill-after=5s "${timeout_seconds}s" \
        "$qemu" \
        -m 256M \
        -serial "file:$serial_log" \
        -monitor stdio \
        -drive "if=pflash,format=raw,file=$repo_root/OVMF.fd,readonly=on" \
        -drive "file=$image,format=raw" \
        -M q35 \
        -display none \
        -no-reboot \
        "${qemu_args[@]}" >/dev/null 2>&1 || true

    local failed=0
    if ! grep -q 'kbd-ok' "$serial_log"; then
        echo "  FAIL: команда, набранная с клавиатуры, не выполнилась"
        failed=1
    fi
    if [[ "$name" == "ps2" ]] && ! grep -Fq 'MiXeD' "$serial_log"; then
        echo "  FAIL: раскладка/Shift врут — ожидалось MiXeD (Shift залипает?)"
        failed=1
    fi
    if [[ "$name" == "usb" ]] && ! grep -q 'HID keyboard ready' "$serial_log"; then
        echo "  FAIL: xHCI не перечислил USB HID клавиатуру"
        failed=1
    fi
    if [[ "$name" == "usb" ]] && ! grep -qE 'reports [1-9][0-9]*' "$serial_log"; then
        echo "  FAIL: HID-отчёты не дошли до драйвера"
        failed=1
    fi
    if [[ "$name" == usb ]]; then
        if [[ $(grep -Fc '[Script] Cancelled by user' "$serial_log") -ne 2 ]] ||
            ! tr -d '\r' < "$serial_log" | grep -ax 'deferred-c' >/dev/null ||
            ! tr -d '\r' < "$serial_log" | grep -ax 'deferred-z' >/dev/null; then
            echo '  FAIL: USB Ctrl+C/Z or typeahead during a command'
            failed=1
        fi
    fi

    if [[ $failed -eq 0 ]]; then
        echo "  PASS ($serial_log)"
    else
        echo "  --- tail $serial_log ---"
        tail -40 "$serial_log" || true
        return 1
    fi
}

status=0
selection="${1:-all}"
if [[ "$selection" == "all" || "$selection" == "ps2" ]]; then
    run_case ps2 || status=1
fi
if [[ "$selection" == "all" || "$selection" == "usb" ]]; then
    run_case usb -machine i8042=off -device nec-usb-xhci,id=xhci -device usb-kbd,bus=xhci.0 || status=1
fi

exit $status
