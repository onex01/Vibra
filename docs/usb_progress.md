# USB — реальный статус

> BOT-накопители работают через xHCI/EHCI в сценариях QEMU; UHCI — для
> клавиатуры. На T450 EHCI перечислил внутренний хаб `8087:8001` в rc.25.1,
> а xHCI обнаруживает флешку с rc.25.4. Причина оставшихся ошибок записи
> не установлена; см. [журнал прогонов](verified-hardware.md).

## Контроллеры

Тип определяется по PCI `prog_if` (class `0x0C`, subclass `0x03`):

| prog_if | Контроллер | Состояние |
|---|---|---|
| `0x00` | UHCI (USB 1.1) | lifecycle, control/interrupt/bulk, HID-клавиатура |
| `0x10` | OHCI (USB 1.1) | нет драйвера |
| `0x20` | EHCI (USB 2.0) | lifecycle, control/bulk, mass storage, hotplug |
| `0x30` | xHCI (USB 3.x) | lifecycle, control/bulk, HID-клавиатура, storage, hotplug |

`diag usb` печатает все найденные контроллеры, их BAR/MMIO, корневые порты
(`PORTSC`: `CCS`, `PED`, `PP`, скорость, `usb2`/`usb3`) и перечисленные
устройства. Для EHCI также выводится `USBLEGSUP`/`CONFIGFLAG` — по ним видно,
отдала ли прошивка порты в руки ОС.

## xHCI

Путь подключения: BIOS handoff → `HCRESET` → DCBAA/scratchpad →
command ring → event ring/ERST → port reset → Enable Slot → Address Device →
дескрипторы → `SET_CONFIGURATION` → Configure Endpoint.

- EP0 для SuperSpeed — 512 байт; `bMaxBurst` из Endpoint Companion попадает
  в endpoint context, `max_transfer` считается по burst.
- Hotplug: событие `PORT_STATUS_CHANGE` выставляет флаг, `poll_hotplug`
  перечисляет новые устройства и убирает отключённые; block layer
  пересобирает записи USB-дисков. Отключение слота, возврат DMA и защита
  от старых дескрипторов не завершены (F06 в [аудите](known-issues.md)).
- `poll_keyboard()` вызывается из `keyboard::poll_key()` и разбирает
  8-байтовые HID boot-отчёты; прерывания не используются.

Драйвер опрашивает контроллер: во время перечисления на загрузке IRQ ещё
выключены, а MSI/MSI-X — отдельный этап `0.3.x` в дорожной карте.

## UHCI

`drivers/usb/uhci.rs` — control, interrupt и bulk через кадровый список
(SOF 1 мс). Нужен на чипсетах Intel/AMD, где low-speed клавиатуры висят на
USB 1.1-компаньоне. `make uhci-test` проверяет USB-клавиатуру на UHCI.
Наличие bulk-передач не означает поддержку UHCI-накопителей в VFS.

## Mass storage (BOT + SCSI)

`drivers/usb/storage.rs` реализует Bulk-Only Transport для xHCI/EHCI и подмножество SCSI:
`INQUIRY`, `TEST UNIT READY`, `READ CAPACITY(10)`, `READ(10)`, `WRITE(10)`,
`REQUEST SENSE`, `GET_MAX_LUN`, BOT reset. Диски попадают в общий block
layer как `sdX`, поэтому `disks`, `mount`, `df` и VFS работают так же, как с
AHCI/NVMe/IDE.

Проверки:

```sh
make usb3-test         # SuperSpeed-диск, монтирование, hotplug
make usb-storage-test  # mount fat32, ls, cat, запись cp через VFS
```

## EHCI (USB 2.0)

У Lenovo T450 есть `8086:9CB1` (xHCI) и `8086:9CA6` (EHCI), без UHCI.
До rc.25.4 в ранних прогонах все 15 портов xHCI читались как
`PORTSC=0x2a0` (`PP=1`, `CCS=0`). После настройки маршрутизации Vibra
обнаружила флешку на xHCI, а не за хабом EHCI.

`drivers/usb/ehci.rs` реализует только async schedule: периодический список
нужен для interrupt-эндпоинтов, а BOT их не использует; split transactions —
только для USB 1.1 за хабом.

- PCI `prog_if 0x20`, BAR0, legacy handoff, `HCRESET`,
  `CONFIGFLAG.CFL = 1`, `USBCMD` Run+ASE.
- QH и qTD имеют место для расширенной раскладки; адреса берутся через
  `paging::dma_address`, память выделяется ниже 4 ГиБ.
- Control transfers и перечисление, bulk IN/OUT, hotplug по `PORTSC.CSC`.
- `storage.rs` один на два контроллера: `UsbHost { Xhci, Ehci }`,
  диспетчеризация `bulk`/`resolve_stall`/`storage_devices`.

Особенности протокола, на которых легко обжечься: Active в qTD token — бит 7;
horizontal link QH требует тип `01`; overlay QH содержит ссылку на первый
qTD, а не сам qTD; запись `PORTSC` без бита `PE` выключает порт.

Проверка: `make ehci-test` (QEMU `usb-ehci` + `usb-storage`, монтирование,
чтение, hotplug).

## Хабы (класс 09)

Корневой порт 1 EHCI на T450 занят внутренним rate-matching хабом Intel
`8087:8001` на 8 портов:

```text
/:  Bus 001.Port 001: Dev 001, Class=root_hub, Driver=ehci-pci/3p, 480M
    |__ Port 001: Dev 002, If 0, Class=Hub, Driver=hub/8p, 480M
```

Важное уточнение по паспорту с подключённой флешкой: за этим хабом
**ничего нет**. Камера, Bluetooth и сама флешка Linux видит на xHCI:

```text
usb 2-1: new high-speed USB device number 4 using xhci_hcd
usb 2-7: ... 8087:0a2a  (Bluetooth, xhci_hcd)
usb 2-8: ... 04f2:b449  (камера, xhci_hcd)
```

То есть на этой машине USB2-линии разъёмов уходят в xHCI, а EHCI-хаб
существует, но пуст. Раньше в документации было записано, что флешка
висит за этим хабом — это оказалось неверно.

Поэтому класс 09 нужен не как блокер для T450, а для полноты: на других
машинах (внешние хабы, док-станции) устройство вполне может оказаться за
хабом. Перечисление самого хаба уже есть (`kind = "hub"`), но работа с
портами и дочерними устройствами остаётся в дорожной карте.

## PS/2 (i8042)

На ноутбуках встроенная клавиатура обычно висит на i8042, а не на USB.
`keyboard.rs`:

- делает self-test 8042, включает порт (`0xAE`) и scanning (`0xF4`), ждёт ACK;
- проверяет, принят ли бит translation, и при отказе декодирует Scan Code Set 2;
- опрашивает порт `0x64` в `poll_key()` (polling fallback), поэтому ввод
  работает, даже если IRQ1 не доставляется (ACPI/EC, IOAPIC вместо PIC);
- не печатает из ISR — `println!` из прерывания берёт spin-локи и вешает машину.

Диагностика: `diag keyboard` (состояние контроллера, scan set, счётчик IRQ1,
очередь PS/2 и USB HID, число HID-отчётов).

## Проверка в QEMU

```sh
make keyboard-test            # PS/2 и USB HID через monitor sendkey
make keyboard-test KEYBOARD_CASE=usb
make uhci-test                # клавиатура на UHCI
make usb3-test                # SuperSpeed-диск и hotplug
make usb-storage-test         # FAT32 на USB-диске через VFS
make ehci-test                # EHCI-диск: монтирование, чтение, hotplug
```

Ожидаемые строки в `build/keyboard-usb.log`:

```text
[USB] ... xHCI v1.0 (4 ports, CAPLEN=64)
[xHCI] ... legacy handoff: bios_owned=0 os_owned=1
[xHCI] port 1: connected (speed 1 = full)
[xHCI] HID keyboard ready: slot 1 port 1 0627:0001 ep=0x81 mps=8 interval=10
```

QEMU умеет EHCI: `-device usb-ehci,id=ehci -device usb-storage,bus=ehci.0`.
Это стенд `make ehci-test`.

## xHCI на реальном железе: питание портов

`diag usb` на T450 (rc.25.1) показал по всем 15 портам одно и то же:

```text
ctrl0 port1 usb2 0x000002a0 empty dis powered speed 0 (unknown) -> not enumerated
```

`0x2a0` — это `PP=1` (питание есть), `PLS=5` (RxDetect, ожидание
подключения), `CCS=0` (подключения нет). Контроллер работает, но не видит
ни камеры, ни Bluetooth, ни флешки, хотя Linux видит все три.

В rc.25.2 добавлено:

- чтение `HCCPARAMS1.PPC` и включение питания портов (`PORT_POWER`), если
  питанием управляет ПО;
- расшифровка `PORTSC` в `diag usb` (`PLS` с именем состояния,
  `CCS`/`PED`/`PP`/`UNPOWERED`).

## Маршрутизация портов Intel

На некоторых чипсетах Intel USB2-линия может принадлежать EHCI либо xHCI.
Маршрут задают регистры PCI-конфигурации xHCI:

| Смещение | Регистр | Значение в Linux на T450 |
|---|---|---|
| `0xD0` | `XUSB2PR` | `0x000007ff` (11 линий USB2 на xHCI) |
| `0xD4` | `USB2PRM` | `0x000004ff` (маска переключаемых) |
| `0xD8` | `USB3_PSSEN` | `0x0000000f` (4 линии SuperSpeed) |
| `0xDC` | `USB3PRM` | `0x0000000f` (маска переключаемых) |

Linux делает это в `usb_enable_intel_xhci_ports()`. Без записи этих
регистров xHCI видит свои порты пустыми (`CCS=0` при `PP=1` и
`PLS=5 (RxDetect)`), а EHCI при этом держит внутренний хаб — ровно то, что
наблюдалось на T450. `enable_intel_port_routing()` делает то же самое с
`rc.25.4`.

## UNIT ATTENTION после включения

После подачи питания устройство может ответить `CHECK CONDITION` с
`UNIT ATTENTION (0x06)`: «я сбросился». Без повтора первый `READ(10)`
может завершиться ошибкой, из-за чего ФС определяется как `unknown`.
Это один сценарий ошибки обнаружения, не диагноз оставшихся ошибок записи.

`storage::execute()` запрашивает `REQUEST SENSE` и повторяет команду при
`0x06` и `0x02 (not ready)`, до пяти раз с растущей паузой. Сброс
BOT-сессии остаётся только для настоящих сбоев канала.

## Надёжность bulk: восстановление endpoint

Неудачная bulk-передача может оставить endpoint xHCI в состоянии Halted:
следующие операции не пройдут до восстановления. На T450 наблюдались
`I/O error` и восстановление после повторных действий, но само это
наблюдение не подтверждает состояние контроллера в каждом отказе.

`recover_endpoint()` делает `Reset Endpoint` и `Set TR Dequeue Pointer`
(Endpoint ID в битах 20:16 поля status, DCS из текущего состояния кольца),
после чего transfer повторяется один раз. Код завершения печатается в
лог — без него `I/O error` не с чем сопоставить.

## Что ещё не сделано

- OHCI (USB 1.1, NEC/AMD/VIA) — не начато.
- USB HID на EHCI — не поддержан: там только mass storage.
- Хабы (класс 09): перечисление есть, устройства за хабом не обслуживаются.
- MSI/MSI-X и прерывания вместо polling — серия `0.3.x`.
- Несколько USB-накопителей одновременно и стабильные `sdX` между
  переподключениями — `rc.28`.

## Ограничение по железу

Успешная загрузка в QEMU не подтверждает физический USB. Подтверждение —
запись в [verified-hardware.md](verified-hardware.md) после прогона на
реальной машине.
