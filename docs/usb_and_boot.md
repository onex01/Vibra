# USB и загрузка

> Инженерные заметки о текущем состоянии USB — в
> [usb_progress.md](usb_progress.md). Этот файл описывает образы и процедуры
> проверки; при расхождении приоритет у `usb_progress.md` и кода.

## Реальный статус USB

xHCI, UHCI и EHCI проходят полный lifecycle в QEMU; xHCI/UHCI дают ещё и
ввод (HID boot keyboard), а все три — накопители через BOT + SCSI.
`make keyboard-test`, `make uhci-test`, `make usb3-test`,
`make usb-storage-test` и `make ehci-test` проверяют это автоматически.

На Haswell/Broadwell часть USB2-портов может переключаться между EHCI и
xHCI. На обследованном T450 флешка подключена к xHCI, а внутренний хаб EHCI
8087:8001 пуст. Это подтверждено Linux-паспортом и предыдущими прогонами
Vibra. Состояние нового запуска нужно сверять по diag usb и
[аппаратному отчёту](verified-hardware.md).

До теста на реальном оборудовании не включайте USB в обязательный boot path.

## QEMU

```sh
./build.sh setup
./build.sh debug
./build.sh qemu-usb
make ehci-test          # EHCI + usb-storage, монтирование и hotplug
```

`qemu-usb` добавляет эмулируемые xHCI keyboard/mouse только для разработки.
`make ehci-test` поднимает `usb-ehci` и USB2-накопитель. Смотрите serial log;
успешная загрузка QEMU не подтверждает физический USB.

## Образы

`./build.sh iso` и `./build.sh usb` создают экспериментальные образы. Для
UEFI-only теста x86_64 используйте `./build.sh uefi-usb`: он создаёт GPT disk
с FAT32 EFI System Partition и fallback loader
`EFI/BOOT/BOOTX64.EFI`. На тестовой машине отключите Secure Boot.

Имена образов версионированы: `vibra_<DATE>_<VERSION>.iso`,
`vibra-debug_<DATE>_<VERSION>.iso`, `vibra-uefi_<DATE>_<VERSION>.img`,
`vibra-usb_<DATE>_<VERSION>.img`,
`vibra-usb-debug_<DATE>_<VERSION>.img`. Симлинки без даты
(`build/vibra.iso` и т.д.) сохранены для скриптов.

### Debug-образ с тремя разделами

`make usb-debug` создаёт GPT-образ:

1. `VIBRA-ESP` — FAT32 с Limine;
2. `VIBRA` — FAT32 с `kernel.elf`; Limine грузит его по метке
   (`fslabel(VIBRA):/kernel.elf`);
3. `VIBRALOG` — FAT32 с пустым `/VIBRA.LOG`. Кластеры выделяются при записи.

`make iso-debug` добавляет те же `VIBRA` и `VIBRALOG` к гибридному ISO через
`xorriso -append_partition`. Такой ISO нужно записать на USB: с CD/DVD лог
физически не записать, и ядро честно сообщает об этом. Проверка —
`make debug-image-test` и `make iso-debug-test`.

`./build.sh iso-smoke` проверяет сам гибридный ISO: загружает его через
`-cdrom` в UEFI (OVMF) и BIOS (SeaBIOS) и требует boot-маркеры и prompt
`vibra:/>` в serial-логе. Это проверка именно съёмочного образа, а не
`build/hdd.img`.

Сначала проверьте `build/vibra-uefi.img` в QEMU/OVMF. Скрипт никогда не пишет
образ на физическое устройство. Для реального запуска вручную выберите
отдельный тестовый USB-носитель, сверьте его модель/размер и запишите образ
только после проверки имени устройства. Не используйте носитель с данными.

## Контроллеры USB

Тип контроллера определяется по PCI `prog_if` (class 0x0C / subclass 0x03):

| prog_if | Тип | Статус |
|---|---|---|
| 0x00 | UHCI (USB 1.1, Intel/VIA) | поддерживается: control, interrupt, bulk |
| 0x10 | OHCI (USB 1.1, NEC/AMD/VIA) | не поддерживается |
| 0x20 | EHCI (USB 2.0) | поддерживается: control, bulk, storage, hotplug |
| 0x30 | xHCI (USB 3.x) | поддерживается: control, bulk, HID, storage, hotplug |

Клавиатуры low-speed на чипсетах Intel и AMD SB подключены к UHCI-компаньону,
поэтому без UHCI-драйвера они не работали вовсе. EHCI нужен для
high-speed-устройств (флешек) на USB2-портах. На большинстве машин с USB3
флешка работает и через xHCI. На обследованном ThinkPad T450 флешка
подключена к xHCI, за внутренним хабом EHCI устройств не обнаружено.

## Логи на носителе

Обычная загрузка (`log=ram` или параметр отсутствует) оставляет оба журнала
в памяти. `KERNEL.ELF` и `EFI/BOOT/BOOTX64.EFI` не дают разрешения на запись.

В `limine-debug.conf` задано `cmdline: log=vibralog`. Для `VIBRA.LOG` и
`SHELL.LOG` требуется единственный подходящий доступный для записи том FAT32
с меткой `VIBRALOG`. При нескольких томах можно указать `log=vibralog:1234-ABCD`,
где `1234-ABCD` — идентификатор FAT из BPB (`blkid`, поле UUID), не GPT PARTUUID.
При неоднозначности, ошибке параметра или отсутствии приёмника остаётся RAM.
`log scan` показывает результаты поиска, `log attach` повторяет его.

## Host dependencies

`./build.sh doctor` определяет Debian/Ubuntu и Fedora/RHEL-подобные системы и
показывает команду установки пакетов. Инструкции вручную приведены в корневом
README.

## Диагностика отсутствующей флешки T450

В новом аппаратном отчёте с iso-debug-noserial внутренний SSD и три его
NTFS-раздела обнаружены. На дополнительных фотографиях diag usb видит
накопитель 1908:1320 Generic Flash-Disk на xHCI port1, high-speed,
3840 МиБ, 7864320 секторов. В mass storage указано connection 1, not
registered. Следовательно, этот прогон дошёл до SCSI READ CAPACITY, а
остановка находится между регистрацией блочного диска и разбором разделов.
Причина требует отдельной проверки block layer. Загрузка через UEFI сама
по себе подтверждает только чтение носителя прошивкой.

Для следующего запуска сохраните полный вывод следующих команд.

    version
    diag usb
    disks -v
    log sink
    log scan

В diag usb важны секции xHCI, xECP, root ports, devices, mass storage и
маршрутизация D0/D4/D8/DC. Они разделяют отсутствие соединения на порту,
ошибку перечисления, карантин контроллера и отказ регистрации SCSI-диска.
Если устройство присутствует как storage, но имеет статус not registered,
новый diag usb выводит last registration failure со стадией и FsError.
Ошибка сохраняется отдельно от живого SCSI-диска. История хранит до
64 последних отказов, включая отключённые и недоступные устройства.
Успешная регистрация того же подключения удаляет его ошибку, перезагрузка
очищает историю. Дополнительно нужна точная ошибка BLK из журнала загрузки.
Разметку и системный SSD ради этой диагностики изменять не требуется.

В маршрутизации Intel исправлены две подтверждённые хостовой регрессией
ошибки. Драйвер использует маски USB2PRM/USB3PRM вместо констант для 16/4
портов и сначала включает SuperSpeed, затем переключает USB2. Недоступная
PCI-конфигурация со значением ffffffff отклоняется без записи. Снимок legacy
ownership для diag usb теперь сохраняется после handoff. Эти изменения
требуют аппаратного прогона. В присланном отчёте флешка уже перечислилась,
поэтому данные ошибки маршрутизации не установлены как причина её
отсутствия в disks.
