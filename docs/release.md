# Сборка и релиз

## Версия

Авторитетные значения находятся в двух файлах — `KERNEL_VERSION` в
`kernel/src/version.rs` и `[package].version` в `kernel/Cargo.toml`.
Они должны совпадать. `Cargo.lock` обновляется Cargo и коммитится вместе
с ними. `Makefile` читает версию для имён образов, `kernel/build.rs`
добавляет дату, время, Git commit, состояние рабочего дерева и профиль.
Команды ядра `version` и `uname -a` показывают идентификатор сборки.

### Правила для агентов

Утилита `scripts/version.py` использует стандартную библиотеку Python 3.11
или новее. Её тесты работают во временных каталогах и репозиториях.
Строка `KERNEL_VERSION` сохраняется в каноническом однострочном формате
с LF и без комментария в конце строки. Комментарии размещаются выше,
чтобы Makefile и релизные скрипты извлекали то же значение.

Начиная с `0.2.1`, каждая завершённая и проверенная задача с изменением
поведения ядра получает следующий patch в том же коммите. Последовательность
продолжается как `0.2.2`, `0.2.3` и далее. Связанное изменение нескольких
функций может составлять одну задачу с одним номером и одним коммитом.
Не повышать версию за незавершённые прототипы и не откладывать уже готовые
задачи в большой общий коммит.

Изменения только документации, тестов и инструментов могут сохранять
версию ядра. Minor и major меняются по явному решению владельца. Текущий
codename сохраняется до отдельного решения. Поддержка физического оборудования
по-прежнему требует аппаратной проверки независимо от номера версии.

При параллельной работе основной агент интегрирует результаты и единолично
повышает версию. Подагенты сообщают изменённые файлы и результаты тестов.
Номера заранее не резервируются. Перед повышением проверить текущий HEAD
и обе версии, чтобы учесть уже завершённые задачи.

```sh
python3 scripts/version.py show
python3 scripts/version.py bump
cargo +nightly metadata --offline --format-version 1 > /dev/null
make version-check
make task-version-check
```

`bump` работает для исходной стабильной версии вида `MAJOR.MINOR.PATCH`.
Для перехода с prerelease или явного назначения версии применяется `set`.

```sh
python3 scripts/version.py set 0.2.1
cargo +nightly metadata --offline --format-version 1 > /dev/null
make version-check
```

`version-check` сверяет Rust, Cargo.toml и производный Cargo.lock и входит
в `make check`. `task-version-check` дополнительно требует строгого роста
относительно HEAD. Он выполняется перед функциональным коммитом. Для
проверки уже созданного коммита следует выбрать его родителя.

```sh
make task-version-check VERSION_BASE=HEAD^
```

Для проверки целой серии можно передать Git ref, с которого началась работа,
через `VERSION_BASE`. Проверка сравнивает версии, а полноту реализации и
результаты тестов агент проверяет отдельно. Для документационного коммита
достаточно обычного `version-check` и применимых тестов.

После каждой завершённой задачи делается отдельный коммит с авторством
из `AGENTS.md` и записью о проверках. Использовать `[skip release]`, пока
владелец отдельно не разрешил публикацию. Изменение версии не создаёт тег,
не отправляет коммиты и не подтверждает готовность оборудования.

Дату сборки можно зафиксировать для воспроизводимости:

```sh
SOURCE_DATE_EPOCH=1793491200 make iso-release
```

## Имена артефактов

`BUILD_DATE` по умолчанию — `date -u +%Y-%m-%d`. Переопределяется
`make BUILD_DATE=2026-10-31 ...`.

| Цель | Артефакт |
|---|---|
| `make iso` | `build/vibra_<DATE>_<VERSION>.iso` |
| `make iso-release` | `build/vibra-release_<DATE>_<VERSION>.iso` |
| `make iso-debug` | `build/vibra-debug_<DATE>_<VERSION>.iso` |
| `make uefi-usb` | `build/vibra-uefi_<DATE>_<VERSION>.img` |
| `make usb` | `build/vibra-usb_<DATE>_<VERSION>.img` |
| `make usb-debug` | `build/vibra-usb-debug_<DATE>_<VERSION>.img` |

Для совместимости со скриптами и документацией создаются симлинки без даты:
`build/vibra.iso`, `build/vibra-debug.iso`, `build/vibra-uefi.img`,
`build/vibra-usb.img`, `build/vibra-usb-debug.img`.

## Debug-образ с тремя разделами

`make usb-debug` создаёт GPT-образ с тремя томами.

1. `VIBRA-ESP` — FAT32 с `EFI/BOOT/BOOTX64.EFI`,
   `limine/limine.conf` и `kernel.elf`.
2. `VIBRA` — FAT32 с дополнительной копией ядра и конфигурации.
3. `VIBRALOG` — FAT32 с пустым `/VIBRA.LOG`.

UEFI загружает ядро из самодостаточного ESP через `boot():/kernel.elf`.
`scripts/build-debug-esp.sh` создаёт FAT32 ESP и проверяет чтением обратно
все три файла перед публикацией. Размер по умолчанию равен 64 МиБ,
для ISO он задаётся `DEBUG_ESP_MB`, для USB — `USB_DEBUG_ESP_MB`.
Уменьшение допускается до 33 МиБ, если загрузчик, конфигурация и ядро
помещаются в файловую систему.

`make iso-debug` использует этот ESP как EFI El Torito image и добавляет
`VIBRA` и `VIBRALOG` через `xorriso -append_partition`. Копии ядра
и конфигурации в ISO9660 сохранены для BIOS/CD. После изменения схемы
нужно пересобрать ISO и заново записать тестовую флешку.

Сборщики запускают `scripts/check-debug-boot-image.py`, который сверяет
содержимое ESP, VIBRA и копии ISO9660 с выбранными ядром и конфигурацией.
`make iso-debug-test` включает `scripts/qemu-debug-boot-test.py`, который
проверяет загрузку через xHCI USB из отдельного ESP без VIBRA и ISO9660,
затем из полного образа. Тест использует serial и сохраняет исходный
артефакт неизменным.

На фото T450 Limine не открыл `fslabel(VIBRA):/kernel.elf` до запуска
ядра. Этот путь существовал до последних изменений версии. Точная причина
отказа прошивки или конкретного записанного образа пока не установлена.
Проверки QEMU не заменяют аппаратный прогон новой схемы.

На CD/DVD запись невозможна. В debug-образах
`log=vibralog` разрешает запись на единственный подходящий доступный для
записи том `VIBRALOG`, в том числе на отдельном накопителе.

## Локальный полный прогон

```sh
./build.sh doctor
./build.sh setup
make check
./build.sh smoke
./build.sh fs-test
./build.sh vktst-test
./build.sh debug-image-test
./build.sh iso-debug-test
./build.sh iso-release
```

## GitHub Actions

`.github/workflows/kernel.yml` — обычный CI на push/PR: сборка, smoke,
clock/ramfs/ro-mount/bad-fs/nvme/big-fs/iso/shell/fs, vktst, debug-образы,
ISO и матрица загрузок.

`.github/workflows/release.yml` — авторелиз. Запускается в трёх случаях:

| Триггер | Поведение |
|---|---|
| push в `main` | релиз собирается сам, **если** версия в `kernel/src/version.rs` ещё не имеет тега `v<версия>`; `[skip release]` в сообщении коммита отменяет |
| push тега `v*` | пересборка и перезаливка существующего релиза |
| `workflow_dispatch` | вручную; можно задать тег и `force` (пересобрать, даже если релиз есть) |

Job'ы:

1. **prepare** — читает `KERNEL_VERSION`/`KERNEL_CODENAME`, вычисляет тег
   (`v<версия>`), решает `should_release`, ставит `prerelease` для `-rc.*`;
2. **build** — packages + nightly, `doctor`, `setup`, бюджеты предупреждений,
   `build`, `smoke`, `fs-test`, затем `iso-release`, `iso-debug`,
   `uefi-usb`, `usb`, `usb-debug`; проверяет debug-образы загрузкой в QEMU;
   собирает `dist/` (только файлы текущей версии), `SHA256SUMS`,
   `MANIFEST.txt`, `RELEASE_NOTES.md`;
3. **publish** — создаёт тег, если его ещё нет, и публикует релиз с notes из
   `scripts/release-notes.sh`.

Описание релиза генерируется, а не пишется руками: раздел под текущую версию
из `CHANGELOG.md`, список коммитов с предыдущего тега, таблица образов с
размерами и контрольными суммами, известные ограничения.

```sh
# то же самое локально, без GitHub
make dist              # все образы + dist/{SHA256SUMS,MANIFEST.txt,RELEASE_NOTES.md}
make release-notes     # только текст описания для build/dist
```

### С serial или без

Debug-образ существует в двух вариантах, разница — только в наличии канала
COM1:

| Образ | Когда брать |
|---|---|
| `vibra-debug_*` | есть COM-порт и нужен полный serial-лог (или QEMU с `-serial`) |
| `vibra-debug-noserial_*` | COM-порта нет **или** важна скорость: каждый символ в UART при 115200 занимает 87 мкс, и на длинном выводе это заметно |
| `vibra-release_*` | нужна только скорость, раздел логов не нужен |

Boot-лог в обоих debug-вариантах пишется в `/VIBRA.LOG` на разделе
`VIBRALOG`, поэтому `noserial` не теряет диагностику — только мгновенный
поток в терминал.

```sh
./build.sh iso-debug-noserial   # build/vibra-debug-noserial_<DATE>_<VERSION>.iso
./build.sh usb-debug-noserial   # build/vibra-usb-debug-noserial_<DATE>_<VERSION>.img
./build.sh debug-variants       # все четыре debug-образа
NOSERIAL=1 bash scripts/qemu-debug-image-test.sh <образ>   # проверка по /VIBRA.LOG
```

То же есть в меню: `./build.sh` → `3) Build images`.

### Выпуск версии

Для локальной проверенной задачи сначала обновить версию по правилам выше,
добавить запись в `CHANGELOG.md` и пройти обязательные проверки из `AGENTS.md`.
При обычном patch не требуется менять `Makefile`, `kernel/build.rs` или
исторические номера в документации.

```sh
make check
make task-version-check
./build.sh smoke
./build.sh fs-test
./build.sh vktst-test
./build.sh debug-image-test
# Добавить проверенные файлы и сверить git diff --cached
git diff --cached --check
# Сохранить git config user.* и добавить подпись агента из AGENTS.md.
git commit -m "[skip release] Описание завершённой задачи" \
  -m "Co-authored-by: Codex <ai@vibra.local>"
```

Перед внешней публикацией дополнительно выполняются проверки затронутых
подсистем, `foreign-disk-test`, `boot-log-test`, `iso-debug-test` и сборка
`iso-release`. Push, тег и GitHub Release выполняются только по отдельному
указанию владельца. Действующий workflow автоматически публикует новую
версию при push в `main`, если коммит не содержит `[skip release]`.
Push тега `v*` и ручной запуск workflow также могут опубликовать релиз.

Для отладочного ISO с serial используется следующая команда.

```sh
make iso-debug
```

После сборки проверить `version` в ядре. Команда показывает номер версии,
Git commit, состояние дерева и профиль. `make iso-debug-noserial` собирает
вариант с отключённым COM1.

### Что попадает в релиз

| Файл | Назначение |
|---|---|
| `vibra-release_<DATE>_<VERSION>.iso` | релизный ISO (UEFI+BIOS), UART выключен |
| `vibra-debug_<DATE>_<VERSION>.iso` | отладочный ISO: serial-лог, разделы `VIBRA` и `VIBRALOG` |
| `vibra-usb_<DATE>_<VERSION>.img` | образ для флешки, GPT+ESP |
| `vibra-usb-debug_<DATE>_<VERSION>.img` | флешка с тремя разделами для разбора проблем на железе |
| `vibra-debug-noserial_<DATE>_<VERSION>.iso` | то же без COM1: скорость release, лог на `VIBRALOG` |
| `vibra-usb-debug-noserial_<DATE>_<VERSION>.img` | то же на флешке |
| `vibra-uefi_<DATE>_<VERSION>.img` | минимальный GPT/ESP-образ |
| `SHA256SUMS` | контрольные суммы всех файлов |
| `MANIFEST.txt` | версия, коммит, дата, тулчейн, SHA256 `OVMF.fd` |
| `RELEASE_NOTES.md`, `CHANGELOG.md` | описание релиза и полная история |
