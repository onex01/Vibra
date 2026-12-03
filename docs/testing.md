# Тесты и критерии приёмки

Все проверки запускаются из корня репозитория. QEMU-тесты используют
`build/hdd.img` и `OVMF.fd`, поэтому сначала нужны `./build.sh setup` и
`make build` (или `./build.sh build`).

## Быстрый набор

| Команда | Что проверяет | Обязательные пакеты |
|---|---|---|
| `make check` | debug + no-default сборки и бюджет предупреждений | rustup/nightly, python3 |
| `make smoke` | UEFI boot, маркеры boot-пути, prompt, heartbeat | qemu, mtools |
| `make clock-test` | `date`, `uptime`, `diag timer`, `/proc/uptime`, `ls /` | qemu, mtools |
| `make ramfs-test` | корневой RamFS: `ls`, запись, `hostname`, `/var/log/boot.log`, heap stress | qemu, mtools |
| `make ro-mount-test` | FAT32 read-only по умолчанию, запись с `rw`, сохранность назначения `mv` при отсутствующем источнике; `touch` отклоняется на RO, создаёт пустой файл и сохраняет существующий на RW | qemu, mtools, dosfstools, python3 |
| `make bad-fs-test` | битые FAT32/ext2/NTFS/MBR не роняют ядро | qemu, python3 |
| `make nvme-test` | NVMe Identify/queues, 32K-кластеры, файл 200K, `diag heap-check` | qemu, mtools |
| `make build-script-test` | `./build.sh`: таблица команд, меню, соответствие командам CI, существование make-целей | bash, make |
| `make noserial-test` | загрузка без COM1 (`-serial none`) до shell по debugcon-маркерам | qemu |
| `make serial-input-test` | ввод через COM1 (`-serial stdio`), а не через monitor | qemu |
| `make usb3-test` | xHCI SuperSpeed: USB3-диск, монтирование, hotplug (device_del/device_add) | qemu |
| `make usb-storage-test` | USB-накопитель на xHCI через VFS: `mount fat32`, `ls`, `cat`, запись `cp` | qemu, mtools |
| `make ehci-test` | EHCI (USB 2.0): USB2-диск, монтирование, чтение, hotplug | qemu, mtools |
| `make boot-log-test` | запись `/VIBRA.LOG` на раздел `VIBRALOG` и инкрементальный flush | qemu, mtools |
| `make iso-test` | ISO9660 с CD-ROM (ATAPI), Joliet/Rock Ridge, подкаталог | qemu, genisoimage |
| `make big-fs-test` | NTFS 2 ТБ, GPT-раздел за 2 ТБ, MBR на NVMe 4Kn, exFAT по метке, FAT16-диагностика | qemu, ntfs-3g, mtools, python3 |
| `make shell-test` | Tab, история, `help`, `diag timer`, отсутствие битого prompt | qemu, mtools |
| `make fs-test` | FAT32/ext2/ext4/NTFS read-only и MBR-раздел | qemu, mtools, e2fsprogs, ntfs-3g, util-linux |
| `make vktst-test` | `vktst run all`, `free`, `top -b`, `tree` из `/proc` | qemu, mtools |
| `make debug-image-test` | три раздела USB debug-образа и запись `/VIBRA.LOG` | qemu, mtools, util-linux |
| `make iso-debug-test` | debug ISO на USB: разделы и запись лога | qemu, mtools, util-linux, xorriso |
| `make keyboard-test` | PS/2 и USB HID через monitor `sendkey` | qemu, python3 |
| `make uhci-test` | USB-клавиатура на UHCI (как на чипсетах Intel/AMD) | qemu |
| `make iso-smoke` | загрузка гибридного ISO в UEFI и BIOS | qemu, xorriso, OVMF, SeaBIOS |
| `BOOT_ITERATIONS=10 python3 scripts/qemu-boot-matrix.py` | повторяемость загрузки | qemu, python3 |

Расширенный локальный прогон перед релизом (не список шагов CI):

```sh
./build.sh doctor
./build.sh setup
make check
./build.sh smoke
./build.sh clock-test
./build.sh ramfs-test
./build.sh ro-mount-test
./build.sh bad-fs-test
./build.sh nvme-test
./build.sh big-fs-test
./build.sh iso-test
./build.sh usb3-test
./build.sh usb-storage-test
./build.sh ehci-test
./build.sh boot-log-test
./build.sh noserial-test
./build.sh build-script-test
./build.sh serial-input-test
./build.sh shell-test
./build.sh fs-test
./build.sh vktst-test
./build.sh debug-image-test
./build.sh iso-debug-test
./build.sh keyboard-test
./build.sh uhci-test
./build.sh iso
make iso-smoke
./build.sh uefi-usb
BOOT_ITERATIONS=100 python3 scripts/qemu-boot-matrix.py
```

На CI без KVM QEMU работает через TCG, поэтому таймауты заданы с запасом:
`SMOKE_TIMEOUT`, `BOOT_TIMEOUT`, `RAMFS_TEST_TIMEOUT`, `RO_MOUNT_TEST_TIMEOUT`,
`BAD_FS_TEST_TIMEOUT`, `NVME_TEST_TIMEOUT`, `BIG_FS_TEST_TIMEOUT`,
`SHELL_TEST_TIMEOUT`, `FS_TEST_TIMEOUT`, `KEYBOARD_TEST_TIMEOUT`.

## Что проверяет Kernel CI

Источник — [kernel.yml](../.github/workflows/kernel.yml). Среди проверок:

- `fs-test` сверяет маркеры в общем логе, но не подтверждает отдельным
  маркером чтение после повторного `mount`; `sync: done` не проверяет сброс
  кэша. `ro-mount-test` проверяет хеш RO-образа и читает RW-копию с хоста.
  Счётчик свободных кластеров FSInfo в этой фикстуре помечен как неизвестный:
  проверка не покрывает его обновление при освобождении кластеров.
- `bad-fs-test` пробует в том числе MBR-раздел без ФС *внутри* диска;
  это не проверка доступа за границу раздела. `big-fs-test` не покрывает
  SATA 4Kn, а `iso-test` не перечисляет большой каталог ATAPI.
- `usb3-test` проверяет одно переподключение xHCI после `umount`.
  Отдельных шагов `usb-storage-test`, `ehci-test`, `boot-log-test`,
  `noserial-test` и `serial-input-test` в Kernel CI нет.
- Kernel CI по умолчанию запускает boot matrix на 10 загрузок, для
  приёмки нужно 100. Матрица требует ранний serial-маркер, VMM и
  heartbeat, а не приглашение shell (`smoke` проверяет его отдельно).
- Тесты debug-образов читают файл лога с образа. Тесты panic/fault
  проверяют отчёт при диагностическом вызове, не отказ контроллера
  и не изоляцию пользовательских процессов.

Проверки, которые ещё нужны для приёмки, перечислены в
[статическом аудите](known-issues.md) и
[чек-листе 0.2.0](roadmap.md#020-финал--критерии).

## exFAT-фикстура

`mkfs.exfat` умеет только форматировать том, а положить в него файлы без
root и loop-устройства нечем. Поэтому `scripts/mk-exfat-fixture.py` собирает
образ вручную: boot sector с checksum, FAT, cluster heap, entry set
`0x85`+`0xC0`+`0xC1`, метка `0x83`. В образе есть contiguous-файл,
подкаталог и файл из двух кластеров через FAT — так проверяется и разбор
каталога, и порядок цепочки.

## Что считается регрессией

- `ls /` теряет каталоги `dev proc sys cfg home var tmp mnt`;
- `touch`/`cp`/`hostname` сообщают успех, но данные не читаются обратно;
- `/var/log/boot.log` пустой или без `[BOOT]`-маркеров;
- монтирование FAT32 без `rw` пропускает запись;
- повреждённый образ ФС приводит к `KERNEL PANIC` или `[FATAL]`;
- `diag fault-test` не печатает CR2/error code/RIP;
- `diag heap-test` показывает утечку;
- `diag heap-check` находит битый заголовок free-list;
- `diag heap-big 12` не может вырастить кучу (`heap-big: FAILED`);
- `cat` падает в OOM на большом файле. Это известный пробел для FAT32
  и ext2/3/4, а не гарантия, которую уже проверяет CI;
- `vktst run all` показывает `failed`;
- debug-образ не находит `VIBRALOG` или `/VIBRA.LOG` пуст;
- `tree` без аргумента начинает с `/` вместо текущего каталога.

## Ручная проверка на реальном железе

Перед запуском на ноутбуке:

1. Записать `build/vibra-uefi.img` на **отдельный** тестовый USB-носитель.
2. Отключить Secure Boot.
3. Проверить `./build.sh doctor` на хосте.
4. После загрузки выполнить `diag hw`, `diag timer`, `diag keyboard`,
   `date`, `uptime`, `ls /`, `mount` и сохранить лог (`log`, `/var/log/boot.log`).

Результаты записывайте по [шаблону физического прогона](verified-hardware.md#шаблон-для-новой-машины).
Для накопителей разделяйте обнаружение, чтение, запись, сброс и повторное
чтение; используйте [физическую матрицу](known-issues.md#физическая-приёмка).
