---
name: Vibra USB
description: Диагностика USB в Vibra, xHCI, EHCI, UHCI, восстановление endpoint, HID, hotplug и BOT/SCSI.
---

# USB и ввод

Путь от контроллера до команды — `kernel/src/drivers/usb.rs`,
`kernel/src/drivers/usb/{xhci,ehci,uhci,hid,storage}.rs`, `fs/blockdev.rs`,
`keyboard.rs` и `shell/line_editor.rs` внутри `kernel/src/`.

- На шаге 8.5 после запуска таймера перечисляются USB-устройства. Проверяй
  таймауты и для остановившихся часов. Отдельно проверяй отсутствие устройств.
- Для `Reset Endpoint` и `Set TR Dequeue Pointer` DCI занимает биты 20:16
  **control**. Перед исправлением сравни аргументы `command_full` с готовым TRB.
  Проверяй бюджет до снятия события. При ожидании команды нельзя терять HID
  и смену состояния портов. Проверь очереди из 64, 65 и 130 событий.
- Различай сбой bulk и SCSI CHECK CONDITION. Сохраняй sense key, ASC, ASCQ
  и код завершения контроллера. Не выдавай восстановление после сбоя за
  устранение его первопричины. Учитывай владение DMA при отключении устройства.
- После hotplug проверь соответствие слотов, открытых окон и имён дисков.
  Не считай записи разделов отдельными дисками. Не пиши на физический носитель.

Из корня запусти последовательно `make keyboard-test uhci-test usb3-test ehci-test`,
`make usb-storage-test boot-log-test foreign-disk-test`. Проверяй реальное
содержимое тестового образа на хосте и ответы shell после отключения.
Для T450 сверяй данные с `docs/hardware/matrix.md`. Поддержка High Speed
хаба требует подходящего стенда, `usb-hub` QEMU 10.0.13 работает на Full Speed.
