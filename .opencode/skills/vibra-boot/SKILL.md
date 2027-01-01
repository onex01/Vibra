---
name: Vibra Boot
description: Загрузка Vibra через Limine, параметры ядра, выбор приёмника логов и образы UEFI/BIOS.
---

# Загрузка и образы

Порядок инициализации смотри в `kernel/src/{main,lib}.rs`, запросы Limine
также в `kernel/src/boot_log/usb.rs`. `linker.ld` задаёт higher-half ELF64.
При смене таблиц страниц проверь `memory/vmm.rs`, HHDM и адреса framebuffer.
Не сохраняй указатели на освобождённые структуры загрузчика.

- `limine.conf` — обычная загрузка. `limine-debug.conf` — загрузка ядра
  через `boot():/kernel.elf` и `log=vibralog`. `make setup` копирует конфиг в `build/hdd.img`.
  `make build` обновляет в нём только ELF. После правки конфига заново
  выполни `./build.sh setup` на стенде с одноразовым загрузочным образом.
- Debug ESP должен содержать `EFI/BOOT/BOOTX64.EFI`, `limine/limine.conf`
  и `kernel.elf`. Его создаёт `scripts/build-debug-esp.sh`, размер по умолчанию
  64 МиБ. Для ISO используется `DEBUG_ESP_MB`, для USB — `USB_DEBUG_ESP_MB`.
  VIBRA хранит дополнительную копию ядра и конфигурации. Для BIOS/CD
  сохраняются копии в ISO9660. Не возвращай зависимость UEFI-загрузки
  от поиска отдельного тома по метке.
- `boot_log/policy.rs` разбирает cmdline. По умолчанию, при ошибке или
  повторе параметра — RAM. `log=vibralog:XXXX-XXXX` уточняет FAT Volume ID,
  не отменяя проверку метки. Нельзя выбирать ESP по имени файла.
- До перечисления USB не выбирай диск. При изменении топологии перепроверь
  кандидатов. `log scan` должен оставаться только читающим. Образы собирают
  `Makefile`, `scripts/build-usb-debug.sh` и `scripts/build-log-partition.sh`.
  Сборщики вызывают `scripts/check-debug-boot-image.py`, который сверяет
  ядро и конфигурацию в готовом образе с исходными файлами.

Приёмка выполняется из корня командами `make host-test`, `./build.sh smoke`,
`make foreign-disk-test`, `make boot-log-test`, `make debug-image-test`
и `make iso-debug-test`. Последняя запускает `scripts/qemu-debug-boot-test.py`
с отдельным ESP без VIBRA/ISO9660 и полным образом через xHCI USB.
Этой проверке нужен serial.
Для изменений загрузчика добавь `make iso-smoke`. Проверяй heartbeat после
shell, читаемый с хоста журнал в debug-режиме и неизменность чужих образов.
После изменения схемы образ надо пересобрать и заново записать на тестовый
носитель. Успешная загрузка в QEMU не подтверждает поддержку прошивки T450.
