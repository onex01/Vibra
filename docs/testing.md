# Тесты и критерии приёмки

Все проверки запускаются из корня репозитория. QEMU-тесты используют
`build/hdd.img` и `OVMF.fd`, поэтому сначала нужны `./build.sh setup` и
`make build` (или `./build.sh build`).

Хостовые тесты можно запускать до `setup`. `scripts/host-test.sh` вызывает
Cargo для установленной архитектуры хоста вне действия `build-std` из
`.cargo/config.toml`. Для локальной установки rustup в `.ci/` пригодится
следующее окружение в Bash.

```sh
export CARGO_HOME="$PWD/.ci/cargo" RUSTUP_HOME="$PWD/.ci/rustup"
export PATH="$CARGO_HOME/bin:/usr/sbin:/sbin:$PATH"
make host-test
```

На стенде `tests/host/memdisk.rs` номера секторов для подмены ошибок чтения
и записи заданы в единицах 512 Б. В `tests/editor.rs` команды получают ввод
из очереди. Одинаковая проверка короткой записи из `fs/operations.rs`
выполняется в обоих тестовых бинарниках.

## Быстрый набор

| Команда | Что проверяет | Обязательные пакеты |
|---|---|---|
| `make check` | два варианта dev с бюджетом предупреждений, release без COM1, таблица команд и хостовые тесты | rustup/nightly, python3 |
| `make host-test` | хостовые регрессии без загрузки QEMU и без образов | cargo, rustc |
| `make ext2-image-write-test` | замена содержимого существующего файла, отказы и `e2fsck -fn` на одноразовых чистых ext2-образах, вне VFS | cargo, rustc, e2fsprogs |
| `make ntfs-image-admission-test` | проверка метаданных кандидата на фиксированную замену, отказы чтения и диагностика `ntfsfix -n` на одноразовых NTFS-образах, без записи анализатором | Linux, python3 ≥ 3.10, ntfs-3g |
| `make gpt-fat32-image-test` | [создание нового GPT-образа](gpt-fat32-image.md): проверка GPT, FAT32 и exFAT, отказ при занятом пути и симлинках, состояние публикации при сбоях | Linux, python3 ≥ 3.10, sfdisk, dosfstools, exfatprogs |
| `make edit-test` | редактор: лимиты, UTF-8, отмена, ошибки чтения и сохранения на FAT32 | cargo, rustc |
| `make file-operations-test` | VFS, RamFS и FAT32 в памяти. Glob, границы каталогов и монтирований, отмена до и после публикации, сбои чтения, записи и удаления | cargo, rustc |
| `make usb-move-cancel-test` | Ctrl+C/Z через USB HID во время FAT preflight на общем xHCI, без изменений исходного образа и без публикации назначения | qemu, python3, mtools, dosfstools |
| `make foreign-disk-test` | три загрузки: чужие EFI и KERNEL.ELF, один VIBRALOG по умолчанию, два при явном разрешении; побайтовое сравнение после `sync` | qemu, python3, mtools, dosfstools |
| `make smoke` | UEFI boot, маркеры boot-пути, prompt, heartbeat | qemu, mtools |
| `make timeout-test` | Deadline, PRD, IDENTIFY, стоп двигателя, застрявший CI и late DMA на хосте. QEMU без HPET и invariant TSC с пустым xHCI, SATA, PIT и heartbeat | cargo, qemu, mtools, python3 |
| `make ahci-read-test` | SATA 512 Б через ICH9, ёмкость, FAT32 `ro`, контрольная строка, SHA-256 исходного образа и трасса ATA без записи | qemu, python3, mtools, dosfstools |
| `make clock-test` | `date`, `uptime`, `diag timer`, `/proc/uptime`, `ls /` | qemu, mtools |
| `make ramfs-test` | корневой RamFS: `ls`, запись, `hostname`, `/var/log/boot.log`, heap stress | qemu, mtools |
| `make ro-mount-test` | FAT32 read-only по умолчанию, запись только с `rw` | qemu, mtools, dosfstools |
| `make bad-fs-test` | битые FAT32/ext2/NTFS/MBR не роняют ядро | qemu, python3 |
| `make nvme-test` | NVMe Identify/queues, 32K-кластеры, файл 200K, `diag heap-check` | qemu, mtools |
| `make nvme-format-test` | NVMe отклоняет отдельные/встроенные метаданные и LBA 8 КиБ до создания I/O-очередей, регистрации диска и NVMe I/O | qemu, python3 |
| `make build-script-test` | `./build.sh`: таблица команд, меню, соответствие командам CI, существование make-целей | bash, make |
| `make noserial-test` | загрузка без COM1 (`-serial none`) до shell по debugcon-маркерам | qemu |
| `make serial-input-test` | ввод через COM1 (`-serial stdio`), а не через monitor | qemu |
| `make usb3-test` | xHCI SuperSpeed: USB3-диск, монтирование, hotplug (device_del/device_add) | qemu |
| `make usb-storage-test` | USB-накопитель на xHCI через VFS. `mount fat32`, `ls`, `cat`, перезапись, `cp -r` с glob и `mv` с проверкой содержимого образа | qemu, mtools, dosfstools |
| `make usb-recovery-test` | Синтетические xHCI MMIO/DMA: DCI, очереди 64/65/128/130, HID/CSC, Disable Slot, AC64 и граница 4 ГиБ, EP0 short + status, замена устройства при перечислении, восстановительные интервалы reset/SET_ADDRESS, поздний completion после карантина; EHCI PCI handoff и CSC при reset; BOT capacity, `06/28/00` без повтора WRITE(10), карантин после неудачного BOT reset, отказ whole-LUN flush `05/20/00` и `05/24/00` для всех окон одного подключения, отличие от отложенного sense | host Cargo |
| `make usb-cycle-test` | Подключение второго SuperSpeed-диска при работающем первом и USB HID, запись в раздел с проверкой байтов образа на хосте, повторное использование слота без наследования результата барьера и стабильность имён; обычный `umount` сохраняет недоступный USB RW, `umount -f` снимает его с предупреждением | qemu, Python, dosfstools, mtools |
| `make ehci-test` | EHCI (USB 2.0): USB2-диск, монтирование, чтение, hotplug | qemu, mtools |
| `make boot-log-test` | инкрементальный flush обоих журналов без повторов при USB hotplug; отказ записи после переподключения самого приёмника; сохранение префиксов при перезагрузке; отказ `rw` для VFS, контрольный файл и `fsck.fat -n` | qemu, mtools, dosfstools |
| `make boot-log-readonly-test` | два одноразовых образа: FAT-атрибут ReadOnly отдельно на `VIBRA.LOG` и `SHELL.LOG`; проверяются содержимое, атрибуты, сторонний файл и `fsck.fat -n`. При ReadOnly у `VIBRA.LOG` сравнивается весь образ | qemu, mtools, dosfstools |
| `make iso-test` | ISO9660 с CD-ROM (ATAPI), Joliet/Rock Ridge, подкаталог | qemu, genisoimage |
| `make big-fs-test` | NTFS 2 ТБ, GPT-раздел за 2 ТБ, MBR на 4Kn, exFAT по метке, FAT16-диагностика | qemu, ntfs-3g, mtools, python3 |
| `make shell-test` | Tab, история, `help`, `diag timer`, отсутствие битого prompt | qemu, mtools |
| `make btrfs-test` | Btrfs RO, раздел, многоуровневое дерево, CRC, проверка копии на FAT32 | qemu, btrfs-progs, mtools, dosfstools, util-linux, python3 |
| `make fs-test` | FAT32/ext2/ext4/NTFS read-only и MBR-раздел | qemu, mtools, e2fsprogs, ntfs-3g, util-linux |
| `make vktst-test` | `vktst run all`, `free`, `top -b`, `tree` из `/proc` | qemu, mtools |
| `make debug-image-test` | три раздела USB debug-образа и запись `/VIBRA.LOG` | qemu, mtools, util-linux |
| `make iso-debug-test` | debug ISO на USB: разделы и запись лога | qemu, mtools, util-linux, xorriso |
| `make keyboard-test` | PS/2 и USB HID через monitor `sendkey` | qemu, python3 |
| `make ps2-mount-test` | `version` → `mount` без аргументов → PS/2-команда; отдельно проверяет приглашение после `mount` и ввод при масках IRQ1/IRQ12 и AUX-байте в i8042 | qemu, python3 |
| `make uhci-test` | USB-клавиатура на UHCI (как на чипсетах Intel/AMD) | qemu |

Тесты `boot-log*-test` завершают гостя командой `quit` (ACPI S5), а не
обрывают QEMU во время записи. Они проверяют штатный flush, а не
потерю питания: после принудительной остановки между обновлениями FAT и
каталога может остаться неподключённый кластер.
| `make iso-smoke` | загрузка гибридного ISO в UEFI и BIOS | qemu, xorriso, OVMF, SeaBIOS |
| `BOOT_ITERATIONS=10 python3 scripts/qemu-boot-matrix.py` | повторяемость загрузки | qemu, python3 |

Хостовые тесты подключают тот же `ahci_protocol.rs`, который использует
драйвер, и моделируют поздний DMA по адресу bounce-буфера. Это проверка
логики владения и порядка остановки. Отказ физического HBA требует
отдельной проверки. `ahci-read-test` использует синтетический образ с
одноразовым overlay и проверяет успешный путь. На QEMU 10.0.13
`ide-hd,logical_block_size=4096` не поддерживается. Для SATA 4Kn нужен
отдельный стенд. Результаты NVMe 4Kn и окна 4Kn эту проверку не закрывают.

Полный прогон перед релизом:

```sh
./build.sh doctor
./build.sh setup
make check
./build.sh smoke
make timeout-test
make ahci-read-test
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
- `cat` файла больше 2 МиБ падает в OOM вместо потокового вывода;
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

Результаты и модель машины/прошивки стоит фиксировать в отдельном файле
`docs/verified-hardware.md` (шаблон можно добавить при первом прогоне).

## FAT32 на одноразовом образе

Команда `make write-test` требует dosfstools и mtools. Хостовый адаптер
DiskIo открывает новый образ 64 МиБ. Драйвер ядра создаёт и удаляет
каталог, файл и имя из 255 единиц UTF-16. Затем он 100 раз монтирует
образ, записывает 1025 байт через stage/commit, выполняет sync и unmount.
После каждого цикла fsck.fat -n проверяет структуру, mtype читает файл,
тест сравнивает каждый байт. Это проверка штатной записи. Проверки
отказов на MemDisk запускаются через `make file-operations-test`. Сбой
между удалением псевдонима и остальных секторов LFN может оставить
сиротские записи и потребовать fsck. Автоматического восстановления нет.

FSInfo остаётся подсказкой. Драйвер проверяет все три сигнатуры и
не использует счётчик для решения о наличии места. Неизвестное значение
сохраняется, невозможная арифметика даёт 0xffffffff. После освобождения
подсказка указывает на освобождённый кластер, после выделения — на начало
следующего поиска. Ошибки обновления FSInfo не отменяют запись FAT.

### Сетевые ответы

В make udp-test после эха хост принимает DNS-запросы из QEMU, сверяет
тип и имя, посылает ответ с неверным ID и затем корректный ответ со
сжатым именем. Проверяются адреса A и AAAA в консоли на e1000 и RTL8139.
Публичный DNS не используется. Хостовые тесты net_ip проверяют обрыв
ответа на каждой границе, чужие имена, CNAME, TC и NXDOMAIN.

### Открытые файлы и запись по частям

make file-operations-test проверяет Busy от umount и umount -f при открытых
файлах FAT32, снятие после close и drop, запрет записи в режиме ro. При
последовательной записи в стадию замены драйвер помнит последний кластер.
Тест чередует порции по 511 и 513 байт и пустые записи. Раньше на 80
кластеров приходилось 3485 чтений. Тест ограничивает их число до 960 и
после публикации сверяет каждый байт через заново открытый драйвер.

### Установка на FAT32

make install-test загружает установочный ISO в QEMU q35. Для разметки нужен
sfdisk. Тест устанавливает ядро на существующий FAT32 ESP (sda1) с KEEP.TXT,
сравнивает содержимое ядра и EFI и запускает fsck.fat -n. Все байты за
пределами ESP, включая обе таблицы GPT и второй раздел, должны совпадать.
После извлечения CD проверяются статический адрес 10.0.2.24, загрузка с
DHCP 10.0.2.31 и доступность шлюза. Следующий запуск с изолированным
сетевым портом проверяет таймаут DHCP и сохранение настроек на диске.
Перед последней загрузкой тест повреждает VIBRA.CFG
и проверяет, что ядро выбрало значения по умолчанию и оставило файл на месте.
Для наблюдения по COM1 используется release с serial-debug. Загрузка на
физической машине требует отдельной проверки.

### TCP и HTTP

В make http-test QEMU выдаёт e1000, e1000e и RTL8139 адрес 10.0.2.31.
На e1000e проверяются также `ifconfig up`, повтор команды, отсутствие адреса
и исходящих пакетов до DHCP, отключение и восстановление линка через монитор. Гость получает и продлевает аренду DHCP, затем
проверяет ping шлюза и HTTP GET. Тест net_ip отбрасывает неполные ответы
DHCP, чужие MAC и ID, дубликаты типа сообщения, неверную маску и шлюз.
Сервер на loopback принимает запрос из гостя, проверяет путь и заголовки,
сначала отдаёт укороченный ответ, затем 99 587 байт с нулевыми байтами.
Повторная попытка использует тот же путь. Проверяются отказ перезаписи,
содержимое через mtype и целостность FAT32 через fsck.fat -n. В net_ip
модель собеседника теряет первый SYN и запрос, дублирует пакет, нарушает
порядок и переходит через границу 32-битной нумерации TCP. Парсер HTTP
проверяется с разделением заголовка и данных в каждой позиции.

### Диагностика и переименование FAT32

make file-operations-test проверяет точную точку монтирования, подсчёт
свободных, потерянных и плохих кластеров, пересечение цепочек, цикл, отмену
и отсутствие записи при диагностике. Подставляется устаревший счётчик
FSInfo. make install-test выполняет df и проверяет отчёт fsck в гостевой
системе сразу после установки на GPT ESP.

Для 8.3 → LFN → LFN → 8.3 проверяются единственная запись сектора,
неизменность соседнего файла, первой ссылки, длины и данных за пределами
каталога, инвалидирование старого дескриптора. Отказы после записи сектора
и при сбросе проверяются для rename, remove и truncate. make write-test
дополнительно читает переименованный файл с помощью mtype и проверяет том
через fsck.fat -n.

### Установочный ISO без последовательного порта

    python3 scripts/qemu-install-noserial-test.py build/vibra-installer.iso

Скрипт принимает обычный файл ISO. Требуются QEMU, OVMF.fd, xorriso,
sfdisk, dosfstools и mtools. Тест вводит команды через PS/2, следит за
готовностью shell через debugcon и создаёт временный GPT ESP. После
установки и после загрузки без ISO сравнивает kernel.elf с файлом из ISO,
проверяет FAT32 и сверяет содержимое VIBRA.CFG, включая профиль DHCP
и независимо вычисленную CRC32. Переход во вторую загрузку меняет только
имя хоста в настройках. Тест не обращается к физическим дискам.

Подробности последнего прогона и [запуск готового виртуального диска](qemu-network-install.md).

### UEFI через USB без COM1

`make field-image` создаёт файл в build без перезаписи существующего.
`make field-test` проверяет уже собранный образ. Обоим можно указать один
и тот же `FIELD_IMG=build/name.img`. Сценарий выполняет четыре загрузки QEMU
по очереди, каждый раз загружая Limine с xHCI и вводя `diag field` через
PS/2. USB-образ расширяется до 256 МиБ. Виртуальный SATA содержит тот же
раздел без загрузчика. Первая загрузка проверяет чтение, вторая добавляет
ещё одну USB-флешку с той же меткой и ожидает SKIP. Затем тест изменяет
последний байт резервного массива GPT второй флешки без изменения заголовков.
При третьей загрузке остаётся один допустимый раздел. Четвёртая проверяет
ошибку последнего байта PROBE.BIN на USB при исправном файле на SATA.
Проверяются нулевой прирост записей, возврат приглашения, `reboot` и SHA-256
всех носителей после каждого выхода QEMU. [Порядок проверки T450](hardware/t450/field.md).

### Сверка GPT

`bash scripts/host-test.sh --lib gpt_` проверяет геометрию заголовков,
совпадение GUID диска и массивов, CRC при одинаковом повреждении обеих копий,
чтение каждой копии по одному разу и отказ при ошибке ввода. Дополнение
после последней записи в конце блока исключено из сравнения. Проверены
логические блоки 512, 2048 и 4096 байт, а также запись 1024 байта на двух
блоках. Драйвер принимает размеры записей 128–4096 байт степенями двойки,
до 1024 записей. Несогласованная таблица блокирует регистрацию диска целиком.
Восстановление из одной копии не выполняется. Для развернутого образа
допускается резервный заголовок в пределах носителя по адресу AlternateLBA.

В `make big-fs-test` образ 3 ТиБ имеет две полные таблицы по 128 записей,
первый доступный LBA 34, раздел NTFS за 2 ТиБ и резервный заголовок на
последнем блоке. Диски теста создаются в отдельном временном каталоге.
