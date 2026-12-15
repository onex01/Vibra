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
  с VIBRA и `log=vibralog`. `make setup` копирует конфиг в `build/hdd.img`;
  `make build` обновляет в нём только ELF. После правки конфига заново
  выполни `./build.sh setup` на стенде с одноразовым загрузочным образом.
- `boot_log/policy.rs` разбирает cmdline. По умолчанию, при ошибке или
  повторе параметра — RAM. `log=vibralog:XXXX-XXXX` уточняет FAT Volume ID,
  не отменяя проверку метки. Нельзя выбирать ESP по имени файла.
- До перечисления USB не выбирай диск. При изменении топологии перепроверь
  кандидатов. `log scan` должен оставаться только читающим. Образы собирают
  `Makefile`, `scripts/build-usb-debug.sh` и `scripts/build-log-partition.sh`.

Приёмка из корня: `make host-test`, `./build.sh smoke`, `make foreign-disk-test`,
`make boot-log-test`, `make debug-image-test`, `make iso-debug-test`.
Для изменений загрузчика добавь `make iso-smoke`. Проверяй heartbeat после
shell, читаемый с хоста журнал в debug-режиме и неизменность чужих образов.
