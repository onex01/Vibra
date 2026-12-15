# Состояние разработки — 2026-12-15

`0.2.0-rc.25.8` «Foundation RC25.8» подготовлена на базе `9129f2f`.
Изменения описаны в [журнале версий](../CHANGELOG.md), команды для
воспроизведения проверок — в [testing.md](testing.md).

## Проверки rc.25.8

- `make check`: dev с COM1 — 82 предупреждения из 85, без COM1 — 81 из 88.
  Release без COM1 собран. Хостовые бинарники прошли 22 и 11 проверок,
  одна проверка короткой записи общая для обоих.
- QEMU: `smoke` (15 heartbeat), `fs-test` (включая повторное чтение после
  монтирования), `vktst-test`, `debug-image-test`, `iso-debug-test`,
  `foreign-disk-test`, `boot-log-test`, `usb-storage-test`, `ramfs-test`,
  `ro-mount-test` прошли. Три сценария `foreign-disk-test` сохранили образы
  побайтово. Собран `iso-release`.
- На локальном стенде использованы Rust nightly 2026-12-15 и QEMU 10.0.13.
  Отчёт проверки дисков сохраняется в `build/foreign-disk-test-status.txt`.
  Прогон на железе ещё не проводился.

## Следующий шаг

В работе [ранние часы и AHCI](known-issues.md). Начать с теста неподвижных
часов для `identify_once`, проверить обе границы ожидания и владение DMA
при таймауте. Тест окна 4Kn не покрывает ATA IDENTIFY.
