# Архитектура Vibra Kernel

## Область действия

Vibra Kernel 0.2.0-rc.25.9 — экспериментальное модульное монолитное ядро для
`x86_64-unknown-none`. Оно загружается Limine в UEFI и использует QEMU как
основной тестовый стенд. Реальное оборудование пока не считается
поддержанным; каждый драйвер должен получить отдельную hardware-валидацию.

## Текущий boot path

1. Limine передаёт framebuffer, memory map, HHDM, executable address и ACPI RSDP.
2. Ядро запускает serial, PMM и heap; затем ACPI, PCI-пробы и диагностические
   прототипы драйверов, включая ранний AHCI.
3. `timer::init()`, перечисление USB и инициализация ФС идут до включения IRQ.
4. Ядро устанавливает GDT/IDT, проверяет и активирует копию корня таблиц
   Limine, настраивает syscall, включает IRQ и проверяет доставку тиков.
5. Запускается framebuffer/serial shell.

Не все вызовы на пути загрузки имеют ограниченное ожидание и подтверждённую
остановку DMA. См. [F03 и F04 в аудите](known-issues.md#p0).

### Ввод на реальном ноутбуке

Встроенная клавиатура ноутбука почти всегда подключена к i8042 (EC), а не к USB.
`keyboard.rs` поэтому не полагается на IRQ1:

- `init()` выполняет self-test 8042, включает порт (0xAE) и scanning (0xF4),
  проверяет, что контроллер принял translation в Scan Code Set 1;
- при отказе translation драйвер декодирует Scan Code Set 2;
- `poll_key()` дополнительно опрашивает порт 0x64 (polling fallback), поэтому
  ввод работает, даже если IRQ1 не доставляется (ACPI/EC, IOAPIC вместо PIC);
- ISR не вызывает `println!`: serial/framebuffer используют spin-локи, и печать
  из прерывания вешает машину, если лок уже взят основным кодом.

`diag keyboard` печатает состояние контроллера, scan set, счётчик IRQ1, очереди
PS/2 и USB HID и число HID-отчётов.

### Таймер и время

Аппаратные источники TSC/HPET не зависят от доставки прерываний. Источник
выбирается при `timer::init()` в таком порядке:

1. **TSC**, если `CPUID.80000007H:EDX[8]` подтверждает invariant TSC.
   Частота калибруется по HPET (окно 20 мс) или, если HPET нет, по PIT
   channel 2 (10 мс). Это основной источник на реальном железе: чтение
   `rdtsc` не требует MMIO и не «плывёт» от частоты IRQ.
2. **HPET** — 64-битный основной счётчик. Частота берётся из поля PERIOD
   регистра ID (`1e15 / period_fs`), а не по PCI vendor ID. Бит `ENABLE_CNF`
   (0) включается явно, legacy replacement (1) выключается, чтобы не
   подменять PIT IRQ0.
3. **PIT IRQ0** (100 Гц) — последний вариант, только если нет ни TSC, ни HPET.
   В этом режиме время не продвигается без доставленных тиков.

`interrupts::idt::TICKS` — счётчик IRQ-тиков; при `PitIrq` он лежит в основе
монотонного времени. `uptime`, `date`, тайм-ауты ARP/ICMP и мигание курсора
считаются по `timer::uptime_ms()` / `uptime_ns()`.

Время BIOS читается из CMOS (`0x70/0x71`) в `timer/rtc.rs`: ожидание UIP,
двойное чтение до совпадения, BCD/12-часовой режим, век из поля CENTURY
таблицы FADT. При старте фиксируется пара «Unix-время RTC + монотонные
наносекунды», поэтому `date` показывает реальные дату и время, а не uptime.

После `interrupts::enable()` вызывается `timer::post_init()`: он измеряет
фактическую частоту IRQ-тиков. Если IRQ0 не доставляется вообще (PIC не
подключён, таймер уходит в IOAPIC), поднимается LAPIC timer на векторе 48
(калибровка по монотонным часам, EOI в `isr_timer_apic`), а PIC IRQ0
маскируется. Если и это невозможно, `timer::idle_wait()` не делает `hlt`
(он не вернулся бы без прерываний), а крутится в `spin_loop` — shell
остаётся живым на polling-вводе.

Диагностика: `diag timer` (источник и частота, HPET/TSC, измеренная частота
IRQ, RTC, расхождение IRQ-времени с аппаратным), `date hw` (сырые регистры
CMOS), `diag apic`, `uptime`.

## Подсистемы

| Блок | Роль | Статус |
|---|---|---|
| `memory` | PMM, heap, page tables, VMM | экспериментальный |
| `interrupts`, `gdt` | IDT, PIC, APIC-задел, TSS | PIC baseline; LAPIC timer только как fallback для тиков |
| `timer` | TSC/HPET/PIT часы, CMOS RTC, wall clock | TSC + HPET, RTC синхронизирован; IRQ-тики измеряются |
| `drivers/pci`, `acpi` | обнаружение x86-оборудования | PCI + ACPI; BAR выше 4 ГБ переносятся в низкое MMIO-окно |
| `drivers/usb` | HID boot keyboard на xHCI/UHCI, BOT-накопители и hotplug на xHCI/EHCI | сценарии QEMU; OHCI и UAS нет |
| `fs` | RamFS, VFS, block layer, FAT32 (экспериментальный `rw`), ext2/3/4, NTFS, exFAT и ISO9660 (read-only) | block layer + MBR/EBR/GPT + ext4 extents + exFAT/ISO9660 проверяются в QEMU |
| `drivers/ahci` | SATA + ATAPI CD | ATA read/write и ATAPI `PACKET`/`READ(10)` работают в QEMU |
| `drivers/ide` | PATA/IDE (BIOS legacy) | только чтение, регистрируется в block layer |
| `drivers/nvme` | NVMe | Identify, I/O queues, 512/4096 байт на блок |
| `commands` | shell-команды | `top` (htop-like), `vktst`, `tree`, `free`, `disks` |
| `net` | Ethernet/ARP/IPv4/ICMP | QEMU-ориентированный, без DHCP/TCP |

## Ограничения архитектуры

- ARM64-код является заглушкой и не входит в сборку/поддержку.
- DMA-контракт и ownership страниц ещё не унифицированы, но адрес для
  PRD/PRP уже берётся из таблиц страниц (`paging::dma_address`), а не
  арифметикой `virt - hhdm`.
- Нет единого driver lifecycle: AHCI/NVMe/ATAPI/xHCI инициализируются разными
  путями. Запись через shell требует явного `rw` на FAT32. Приёмник логов
  открывает том отдельно от пользовательского монтирования.
- SMP не включён: работает только BSP, `top` показывает агрегированную
  загрузку и помечает остальные логические CPU как неактивные.
- GUI и `vibra/` не являются ядром release scope.
- NX/XD опционален: `EFER.NXE` включается только при `CPUID.80000001H:EDX[20]`.
  Если в BIOS выключен «Execute Disable Bit», ядро не пишет MSR (иначе `#GP(0)`)
  и не ставит NX-биты в PTE — W^X деградирует, но boot продолжается.

Сначала нужно закрыть потерю данных, владение DMA и ожидания на загрузке;
переход с PIC на LAPIC/IOAPIC и MSI/MSI-X — следующие этапы
[дорожной карты](roadmap.md). Физические наблюдения по USB — в
[журнале прогонов](verified-hardware.md), не в перечне драйверов.
