# USB и загрузка

> Этот файл описывает образы и проверки. Устройство драйверов — в
> [usb_progress.md](usb_progress.md), дефекты и критерии — в
> [статическом аудите](known-issues.md).

## Реальный статус USB

В QEMU `keyboard-test` и `uhci-test` покрывают HID-клавиатуры, а
`usb3-test`, `usb-storage-test` и `ehci-test` — отдельные сценарии для
накопителей. BOT + SCSI подключён к блочному слою **только через xHCI
и EHCI**; UHCI обслуживает клавиатуры. UAS без BOT не поддерживается.

Маршрут USB2 зависит от платформы и настройки портов. На T450 EHCI
перечислил внутренний хаб в rc.25.1, а флешка определяется на xHCI с rc.25.4.
Надёжная запись не подтверждена (см. [журнал прогонов](verified-hardware.md)).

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
3. `VIBRALOG` — FAT32 с предвыделенным `/VIBRA.LOG`.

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
| 0x00 | UHCI (USB 1.1, Intel/VIA) | control, interrupt, bulk; HID-клавиатура, без блочных устройств |
| 0x10 | OHCI (USB 1.1, NEC/AMD/VIA) | не поддерживается |
| 0x20 | EHCI (USB 2.0) | control, BOT-накопители, hotplug; без HID |
| 0x30 | xHCI (USB 3.x) | control, HID-клавиатура, BOT-накопители, hotplug |

На системах с UHCI-компаньоном он может обслуживать low-speed-клавиатуры.
USB2-накопитель не обязательно подключён к EHCI: xHCI тоже обслуживает
USB2. Проверяйте маршрут конкретного порта по `diag usb` и паспорту Linux.

## Логи на носителе

Boot-лог и журнал shell пишутся в `VIBRA.LOG` и `SHELL.LOG`:

1. на раздел с меткой `VIBRALOG`, если он есть;
2. после завершения загрузки — на доступный для записи том FAT32 с
   `KERNEL.ELF` или `EFI/BOOT/BOOTX64.EFI`. Это не обязательно том,
   с которого стартовала Vibra.

Приёмник не зависит от монтирования `ro`. Для физического прогона оставляйте
подключёнными только расходные носители, когда это возможно. `log scan`
показывает найденные кандидаты; `log attach` вручную вызывает поиск.

## Host dependencies

`./build.sh doctor` определяет Debian/Ubuntu и Fedora/RHEL-подобные системы и
показывает команду установки пакетов. Инструкции вручную приведены в корневом
README.
