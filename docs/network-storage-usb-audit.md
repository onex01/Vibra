# Audit and implementation path: storage, USB, and networking

This audit compares `docs/roadmap.md` with the current source tree and the
recent hardware reports. Roadmap status is treated as a claim to verify, not
as proof of real-hardware support.

## Current state

### Filesystems and storage

- FAT32 has an explicit, opt-in read/write mount. It supports staged file
  replacement, cluster ownership checks, FAT mirror handling, and flushes.
  LFN creation works. Direct rename and removal still reject long names.
  FSInfo is advisory. VibraFS already has a separate flat RW implementation
  with 31 entries and in-memory staging (see vibrafs.md). It diverges from
  the FAT32-only rule in AGENTS.md. This work does not extend that exception.
- ext2/ext3/ext4, NTFS, exFAT, ISO9660, and Btrfs are read-only in the kernel.
  Host-side image experiments for ext2/exFAT are narrow experiments, not kernel
  write support. Do not enable RW mounts based on those experiments.
- The VFS has file read/write/seek and staged replacement interfaces, but no
  complete open-flags/fsync/truncate contract. FAT32 provides some operations
  outside a uniform VFS open-mode model.
- The roadmap's FAT32 power-loss, `fsck`-lite, repeated-cycle and open-file
  unmount checks remain important acceptance gaps.

### USB

- xHCI and EHCI BOT/SCSI paths, hotplug, USB storage and xHCI boot keyboard
  exist. This is substantial functionality, not a placeholder-only subsystem.
- UAS is identified but unsupported. Device enumeration behind hubs is not
  implemented. USB storage identity/re-numbering and multi-device stability
  remain roadmap gaps. Controller recovery after command timeout also needs
  dedicated tests and conservative DMA-stop guarantees.
- QEMU coverage does not establish support for all host controllers or
  physical devices. T450 logs show USB storage can enumerate/read, while one
  device rejects cache synchronization and must remain ineligible for writes.

### Networking

- e1000 is connected to the existing ARP/IPv4/ICMP path. RTL8139 was recently
  added to the data path. DHCP, UDP sockets, TCP, DNS, fragmentation and HTTP
  are absent; Wi-Fi discovery is not a Wi-Fi data path.
- Initial networking should stay synchronous/polling until buffers, packet
  validation and timeouts are covered; interrupts/MSI and asynchronous work
  belong after a safe event/ownership model exists.

## Recommended implementation order

1. FAT32 LFN creation and mutations. Keep explicit RW opt-in. Test UTF-16 LFN
   encoding, short-name aliases, case-insensitive collisions, record runs,
   directory growth, and injected write/flush failures; validate disk images
   with `fsck.fat` and reopen them through the kernel driver.
2. FAT32 FSInfo validation/update and allocation accounting. Treat unknown or
   invalid counters as unknown; never let a stale hint decide correctness.
3. FAT32 crash behavior and read-only consistency reporting: deterministic
   write-failure injection, power-cut snapshots, chain ownership/cross-link
   checks, then repeated host/QEMU cycles. Define exact limits and refusal
   behavior for large volumes.
4. VFS write lifecycle: explicit open mode, flush/fsync, truncate, and open
   handle tracking so `umount` refuses active files. Port FAT32 first, keeping
   RO drivers' write behavior explicit.
5. Filesystem expansion only after image-level crash protocol and kernel
   integration tests: exFAT, then ext2; ext4 and NTFS require separate design
   decisions for journal/recovery semantics and metadata checksums. Until then
   retain read-only behavior and clear `NotSupported` errors.
6. USB reliability: command timeout recovery with proven controller/DMA
   quiescence, then stable device identities/multiple devices, then hub
   descriptor and port state handling, bounded recursive enumeration, and
   finally UAS only if a suitable test transport is available.
7. Network foundations: packet parser/checksum tests, link state and NIC
   receive/transmit behavior per supported controller, ARP cache, DHCP and
   UDP, then TCP retransmission/close/window handling, DNS and HTTP. Add QEMU
   user-net fixtures and physical-hardware records at every driver milestone.

Each completed item requires tests and matching documentation. Make one Git
commit per independently verified function; never mark hardware validation as
complete from QEMU alone.

## Сверка с кодом и критерии следующего шага

- **rc.11, 0.4.2.** Изначально тест создания длинного имени возвращал
  NotSupported в Fat32Fs::stage. Теперь создание и mkdir выбирают свободный
  псевдоним ~n, кодируют до 255 единиц UTF-16 и проверяют порядок записей,
  тип, кластер и контрольную сумму. Поиск использует Unicode uppercase из
  Rust без таблицы OEM конкретной ОС. Имена 8.3 сохраняются в верхнем регистре.
  Удалённые серии повторно используются внутри сектора. При росте каталога
  сначала присоединяется обнулённый кластер. За старым концом каталога
  пишутся хвост имени и псевдоним. Барьер предшествует публикации первого
  сектора. При отказе может остаться пустое место в каталоге. Журнала нет.
  Повреждённая последовательность LFN останавливает обход с ошибкой I/O.
- **0.4.3.** Для exFAT начать с создания на одноразовом образе, проверять
  состояние после каждой записи bitmap, FAT, записей каталога и контрольной
  суммы. Для ext2 сверять счётчики групп, bitmap блоков и inode, ссылки и
  каталоги через e2fsck -fn. Для ext3/4 нужны восстановление JBD2 и допуск
  по feature flags, для NTFS согласование MFT, индексов, bitmap и журнала.
  ISO9660 оставить для чтения. До изменения политики проекта новые драйверы
  RW проверять только на образах.
- **rc.30, 0.5.1.** В usb/storage.rs функция discover отказывает при предельном
  ответе READ CAPACITY(10) и блоках вне 512 Б. В usb/xhci.rs и usb/ehci.rs
  распознавание UAS ограничено диагностикой. Проверять BOT на двух дисках,
  отключение во время I/O, запрет старого дескриптора после переподключения,
  затем дочерние порты хаба и маршрутизацию. Отказ SYNCHRONIZE CACHE
  нельзя превращать в успешный flush.
- **0.6.1–3.** RTL8139 уже участвует в RX/TX. В net/arp.rs таблица росла
  без ограничения, в net/ip.rs контрольная сумма считалась по 20 байтам
  даже при IHL > 5, фрагменты передавались в ICMP. Проверять доставку UDP
  через QEMU, выдачу и продление аренды, DNS на локальной зоне, затем TCP
  с потерями и HTTP GET с побайтовой сверкой тела. Ассемблерные naked_stub
  в task и syscall служат точками входа.

## Воспроизведение проверки FAT32

Из корня выполнить make file-operations-test, затем

    PATH="$PATH:/usr/sbin" bash scripts/host-test.sh fat_lfn_external_image -- --ignored

Тест создаёт отдельный образ 64 МиБ, проверяет содержимое через mtype
и структуру через fsck.fat -n. Хостовые тесты моделируют отказ публикации,
повреждённые записи, пересечение границы UTF-16 и коллизии.
