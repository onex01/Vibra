---
name: Vibra Interrupts
description: Прерывания x86_64 в Vibra, PIC, APIC, IDT, EOI, взаимодействие таймера с клавиатурой и COM1.
---

# Прерывания и часы

Проверь `kernel/src/interrupts/{mod,idt,pic,apic,msi}.rs`,
`kernel/src/{lib,serial,keyboard}.rs`, `kernel/src/timer/` и `task/`.

- `interrupts::init` готовит IDT, PIC и MSI. Включение прерываний отделено
  от настройки. `without_interrupts` сохраняет прежнее состояние IF.
  Вложенная критическая секция не должна включать IRQ раньше времени.
- Учитывай маршрут запроса при EOI. Проверь IRQ1, IRQ4 (только serial-debug),
  IRQ12 и вектор 48 резервного таймера LAPIC. У `isr_serial` продолжение
  обработки в `serial::handle_interrupt`. Не отправляй второй EOI вслепую.
- Не печатай через `println!` из аппаратного обработчика. Передавай данные
  в ограниченную очередь или счётчики. Не жди лок, занятый прерванным кодом.
- PIT запрограммирован на `TIMER_HZ = 100`. При IF=0 тики могут стоять,
  даже если частота источника ненулевая. У ожидания должен быть конечный
  предел. Нельзя засыпать в `hlt` с удерживаемым спинлоком.

Проверяй из корня `make smoke clock-test keyboard-test serial-input-test noserial-test`
последовательно и `bash scripts/qemu-exception-smoke.sh fault-test` на
образе с serial. Критерии — тики и heartbeat продолжаются после shell,
обе клавиатуры отвечают, ввод без COM1 не задерживает загрузку, отчёт
об исключении содержит ожидаемый адрес и код.
