---
name: Vibra Memory
description: Проверка PMM, VMM, кучи, DMA и типов памяти framebuffer в Vibra Kernel.
---

# Память Vibra

Основные файлы — `kernel/src/memory/{pmm,vmm,paging,heap,dma,mtrr}.rs`,
`kernel/src/framebuffer.rs`, `linker.ld`, `docs/memory.md`.

- Фрейм PMM равен 4096 Б. `alloc_contiguous` возвращает физический адрес,
  `free_contiguous` принимает точное число фреймов. Проверяй фрагментацию,
  край битмапа и переход через `next_hint`. Физически несмежные части
  в начале и конце битмапа нельзя объединять. Считай просмотренные фреймы.
- Начальная куча 8 МиБ, шаг роста 4 МиБ, предел 64 МиБ. Используй
  `try_reserve` и потоковые операции. Сверяй `heap::check` и статистику
  до и после нагрузки. Не увеличивай лимит для обхода проблем чтения.
- Для DMA используй `DmaBuffer` или проверенную трансляцию `paging::dma_address`.
  Не вычисляй физический адрес произвольного указателя вычитанием HHDM.
  До освобождения буфера контроллер должен закончить обращение к нему.
- При смене CR3 проверь отображения ядра, HHDM, стека и framebuffer.
  Не меняй MTRR на стенде. Бит 10 `IA32_MTRR_DEF_TYPE` означает FE.

Приёмка из корня — `make check`, `make smoke`, `make ramfs-test` с проверкой
heap stress, `make nvme-test` для DMA. Для защиты страниц используй
`bash scripts/qemu-exception-smoke.sh fault-test`. Для изменения аллокатора
добавь хостовый тест исчерпания и повторного освобождения ресурсов.
