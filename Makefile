KERNEL_NAME := vibra
# FAT image tools often live in sbin, which is absent from user PATH on
# some distributions. Keep the user's PATH first and pass it to scripts too.
export PATH := $(PATH):/usr/sbin:/sbin
TARGET := x86_64-unknown-none
BUILD_DIR := build
LIMINE_DIR := limine-bin

# Версия берётся из единственного источника — kernel/src/version.rs.
VERSION := $(shell sed -n 's/^pub const KERNEL_VERSION: &str = "\(.*\)";/\1/p' kernel/src/version.rs)
CODENAME := $(shell sed -n 's/^pub const KERNEL_CODENAME: &str = "\(.*\)";/\1/p' kernel/src/version.rs)
BUILD_DATE ?= $(shell date -u +%Y-%m-%d)

# Имена артефактов: vibra_2026-10-31_0.2.0-rc.5.iso
ARTIFACT := vibra_$(BUILD_DATE)_$(VERSION)
DEBUG_ARTIFACT := vibra-debug_$(BUILD_DATE)_$(VERSION)
RELEASE_ARTIFACT := vibra-release_$(BUILD_DATE)_$(VERSION)

ISO_IMAGE ?= $(BUILD_DIR)/$(ARTIFACT).iso
DEBUG_ISO_IMAGE ?= $(BUILD_DIR)/$(DEBUG_ARTIFACT).iso
RELEASE_ISO_IMAGE ?= $(BUILD_DIR)/$(RELEASE_ARTIFACT).iso
# Вариант «без serial»: тот же debug-образ, но без COM1 — быстрее и не
# зависит от наличия UART. Лог при этом всё равно пишется на VIBRALOG.
NOSERIAL_ISO_IMAGE ?= $(BUILD_DIR)/vibra-debug-noserial_$(BUILD_DATE)_$(VERSION).iso
NOSERIAL_USB_IMAGE ?= $(BUILD_DIR)/vibra-usb-debug-noserial_$(BUILD_DATE)_$(VERSION).img
UEFI_IMG ?= $(BUILD_DIR)/vibra-uefi_$(BUILD_DATE)_$(VERSION).img
USB_IMG ?= $(BUILD_DIR)/vibra-usb_$(BUILD_DATE)_$(VERSION).img
USB_DEBUG_IMG ?= $(BUILD_DIR)/vibra-usb-debug_$(BUILD_DATE)_$(VERSION).img
INSTALL_USB_IMAGE ?= $(BUILD_DIR)/vibra-installer.img
INSTALL_ISO_IMAGE ?= $(BUILD_DIR)/vibra-installer.iso

# Загрузчик и прошивку можно закрепить на конкретной версии и SHA256.
# По умолчанию поведение прежнее (latest), но для воспроизводимой сборки:
#   make setup LIMINE_VERSION=v9.2.0 LIMINE_SHA256=<sha> OVMF_SHA256=<sha>
LIMINE_VERSION ?= latest
LIMINE_SHA256 ?=
OVMF_SHA256 ?=
ifeq ($(LIMINE_VERSION),latest)
LIMINE_URL := https://github.com/limine-bootloader/limine/releases/latest/download/limine-binary.tar.xz
else
LIMINE_URL := https://github.com/limine-bootloader/limine/releases/download/$(LIMINE_VERSION)/limine-binary.tar.xz
endif
OVMF_URL ?= https://retrage.github.io/edk2-nightly/bin/RELEASEX64_OVMF.fd

# QEMU можно переопределить из окружения (например, qemu-system-x86_64 из PATH в CI).
QEMU ?= /usr/bin/qemu-system-x86_64

# QEMU environment wrapper: clear env to avoid snap/core20 libs,
# but preserve display-related vars when run in a GUI session.
QEMU_ENV := env -i PATH=/usr/bin:/bin TERM=$(TERM)
ifdef DISPLAY
QEMU_ENV := env -i PATH=/usr/bin:/bin TERM=$(TERM) DISPLAY=$(DISPLAY) XAUTHORITY=$(XAUTHORITY) XDG_RUNTIME_DIR=$(XDG_RUNTIME_DIR)
endif
CARGO := cargo +nightly
SERIAL_DEBUG ?= 1
RELEASE ?= 0

ifeq ($(SERIAL_DEBUG),0)
CARGO_FEATURES := --no-default-features
else
CARGO_FEATURES :=
endif

ifeq ($(RELEASE),1)
PROFILE := release
CARGO_PROFILE := --release
else
PROFILE := debug
CARGO_PROFILE :=
endif

# Путь к собранному ядру (без привязки к диску — нужен и для ISO, и для hdd.img).
KERNEL_ELF := target/$(TARGET)/$(PROFILE)/$(KERNEL_NAME)

# COM1 привязан к stdin/stdout: можно вводить shell-команды из терминала,
# сохраняя графическое окно QEMU для framebuffer-консоли.
## SERIAL configuration: choose how QEMU exposes the serial port.
# SERIAL_MODE: stdio (default), tcp (host TCP port), file (log to file)
SERIAL_MODE ?= stdio
SERIAL_PORT ?= 4444
SERIAL_FILE ?= $(BUILD_DIR)/serial.log

ifeq ($(SERIAL_MODE),tcp)
QEMU_SERIAL := -serial tcp::$(SERIAL_PORT),server,nowait
else ifeq ($(SERIAL_MODE),file)
QEMU_SERIAL := -serial file:$(SERIAL_FILE)
else
QEMU_SERIAL := -serial stdio
endif

QEMU_FLAGS := -m 256M $(QEMU_SERIAL) -monitor none -drive if=pflash,format=raw,file=OVMF.fd,readonly=on \
              -drive file=$(BUILD_DIR)/hdd.img,format=raw -M q35 \
			  -device e1000,netdev=net0 -netdev user,id=net0,hostfwd=tcp::2222-:22

# Run without graphical display if requested
HEADLESS ?= 0
ifeq ($(HEADLESS),1)
QEMU_FLAGS += -display none
endif

# Optional USB devices (xHCI + basic keyboard/mouse)
ENABLE_USB ?= 0
USB_FLAGS := -device nec-usb-xhci,id=xhci -device usb-kbd,bus=xhci.0 -device usb-mouse,bus=xhci.0
ifeq ($(ENABLE_USB),1)
QEMU_FLAGS += $(USB_FLAGS)
endif

.PHONY: all build build-release run-release kernel smoke run clean setup install-kernel iso iso-release install-iso iso-smoke usb uefi-usb install-usb-image install-to-disk run-iso run-bios qemu-usb fs-test keyboard-test uhci-test clock-test ramfs-test ro-mount-test bad-fs-test nvme-test big-fs-test iso-test usb3-test ehci-test shell-test noserial-test serial-input-test check dist release-notes debug-variants iso-debug-noserial usb-debug-noserial build-script-test boot-log-kernel boot-log-test usb-storage-test usb-debug iso-debug read-boot-log vktst-test debug-image-test iso-debug-test iso-debug-noserial-test

all: run

# Только компиляция ядра — без диска. Нужна ISO/USB-сборкам.
# $(CARGO_PROFILE) подставляет --release при RELEASE=1: без этого флаг
# менял только путь KERNEL_ELF, а cargo собирал debug-профиль.
kernel:
	$(CARGO) build -p vibra-kernel $(CARGO_FEATURES) $(CARGO_PROFILE) -Z build-std=core,alloc,compiler_builtins -Z build-std-features

# Сборка ядра И копирование его на диск
build: kernel
	@mkdir -p $(BUILD_DIR)
	@if [ ! -f "$(BUILD_DIR)/hdd.img" ]; then \
		$(MAKE) setup; \
	fi
	@echo "==> Copying kernel to disk image..."
	@mcopy -o -i $(BUILD_DIR)/hdd.img $(KERNEL_ELF) ::/kernel.elf
	@echo "==> Kernel built and installed!"

smoke:
	@QEMU="$(QEMU)" bash scripts/qemu-smoke.sh

# End-to-end проверка FAT32/разделов: второй диск + команды через serial.
fs-test:
	@QEMU="$(QEMU)" bash scripts/qemu-fs-test.sh

# Проверка ввода: PS/2 и USB HID клавиатура (QEMU monitor sendkey).
# KEYBOARD_CASE=ps2|usb|all (по умолчанию all).
keyboard-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-keyboard-test.sh "$(KEYBOARD_CASE)"

.PHONY: ps2-mount-test
ps2-mount-test: build
	@QEMU="$(QEMU)" python3 scripts/qemu-ps2-mount-test.py

# Проверка часов: RTC/date, uptime, diag timer, /proc/uptime и чистота рамфс.
clock-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-clock-test.sh

# Корневой RamFS через VFS: ls, запись/чтение, hostname, /boot.log.
ramfs-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-ramfs-test.sh

# Read-only по умолчанию: запись на FAT32 запрещена без явного `rw`.
ro-mount-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-ro-mount-test.sh

# Повреждённые ФС не должны ронять ядро.
bad-fs-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-bad-fs-test.sh

# NVMe: Identify, I/O queues, block layer, mount auto.
nvme-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-nvme-test.sh

.PHONY: nvme-format-test
nvme-format-test: build
	@QEMU="$(QEMU)" python3 scripts/qemu-nvme-format-test.py

# Большие тома: NTFS 2T, GPT выше 2T, MBR на 4Kn.
big-fs-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-fs-big-test.sh

# Загрузка без COM1: регрессия на зависание в poll_key (heap stress, Step 4).
noserial-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-noserial-test.sh

# Ввод через COM1 (остальные shell-тесты подают клавиши через monitor).
serial-input-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-serial-input-test.sh

# xHCI на SuperSpeed: USB3-накопитель, монтирование и hotplug.
usb3-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-usb3-test.sh

# EHCI (USB 2.0): USB2-накопитель, монтирование и hotplug.
ehci-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-ehci-test.sh

.PHONY: usb-recovery-test usb-cycle-test usb-move-cancel-test
usb-recovery-test:
	@bash scripts/host-test.sh --test usb

usb-cycle-test: build
	@QEMU="$(QEMU)" python3 scripts/qemu-usb-cycle-test.py

usb-move-cancel-test: build
	@QEMU="$(QEMU)" python3 scripts/qemu-usb-move-cancel-test.py

# ISO9660 с CD-ROM через ATAPI: монтирование, имена Joliet/Rock Ridge.
iso-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-iso-test.sh

# Интерактивный shell: Tab, история, help, объединённый test.
shell-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-shell-test.sh

.PHONY: host-test file-operations-test edit-test foreign-disk-test
host-test:
	@bash scripts/host-test.sh

.PHONY: exfat-image-write-test
exfat-image-write-test:
	@bash scripts/host-test.sh --lib exfat_image_write:: -- --ignored --nocapture

.PHONY: ext2-image-write-test
ext2-image-write-test:
	@bash scripts/host-test.sh --lib ext2_image_write:: -- --ignored --nocapture

.PHONY: ntfs-image-admission-test
ntfs-image-admission-test:
	@python3 -B tests/host/ntfs_image_admission.py

.PHONY: gpt-fat32-image-test
gpt-fat32-image-test:
	@python3 -B tests/host/gpt_fat32_image.py

file-operations-test:
	@bash scripts/host-test.sh --lib file_operations::

edit-test:
	@bash scripts/host-test.sh --test editor

.PHONY: timeout-test ahci-read-test
timeout-test: build
	@bash scripts/host-test.sh --lib deadline::
	@bash scripts/host-test.sh --lib ahci_protocol::
	@QEMU="$(QEMU)" python3 scripts/qemu-timeout-test.py

ahci-read-test: build
	@QEMU="$(QEMU)" python3 scripts/qemu-ahci-read-test.py

foreign-disk-test: build
	@QEMU="$(QEMU)" python3 scripts/qemu-foreign-disk-test.py

# Два dev-профиля с контролем предупреждений и настоящая release-сборка.
check: version-check
	@$(MAKE) kernel
	@$(MAKE) kernel SERIAL_DEBUG=0
	@$(MAKE) kernel RELEASE=1 SERIAL_DEBUG=0
	@python3 scripts/check-warning-budget.py
	@$(MAKE) build-script-test
	@$(MAKE) host-test
	@python3 scripts/test-prepare-ssh-keys.py
	@python3 scripts/test-netlog-tools.py
	@python3 -B scripts/test-version.py
	@python3 -B scripts/test-debug-boot-image.py

.PHONY: version-check task-version-check
version-check:
	@python3 -B scripts/version.py check

VERSION_BASE ?= HEAD
task-version-check:
	@python3 -B scripts/version.py check --base "$(VERSION_BASE)"

# Локальная сборка релиза: все образы текущей версии, контрольные суммы,
# манифест и текст описания релиза — в `dist/`. То же самое делает
# .github/workflows/release.yml, но здесь можно проверить без GitHub.
dist:
	@echo "==> Building release images for $(VERSION)"
	@$(MAKE) iso-release
	@$(MAKE) iso-debug
	@$(MAKE) uefi-usb
	@$(MAKE) usb
	@$(MAKE) usb-debug
	@rm -rf $(BUILD_DIR)/dist
	@mkdir -p $(BUILD_DIR)/dist
	@find $(BUILD_DIR) -maxdepth 1 -type f -name "*_$(VERSION).*" -exec cp {} $(BUILD_DIR)/dist/ \;
	@cp CHANGELOG.md $(BUILD_DIR)/dist/CHANGELOG.md
	@(cd $(BUILD_DIR)/dist && sha256sum * > SHA256SUMS)
	@{ \
		echo "version=$(VERSION)"; \
		echo "codename=$(CODENAME)"; \
		echo "tag=v$(VERSION)"; \
		echo "commit=$$(git rev-parse HEAD 2>/dev/null || echo unknown)"; \
		echo "built_at=$$(date -u +%Y-%m-%dT%H:%M:%SZ)"; \
		echo "rustc=$$($(CARGO) -V 2>/dev/null || echo unknown)"; \
	} > $(BUILD_DIR)/dist/MANIFEST.txt
	@scripts/release-notes.sh --tag "v$(VERSION)" --dist $(BUILD_DIR)/dist \
		--out $(BUILD_DIR)/dist/RELEASE_NOTES.md
	@echo "==> dist/ ready:"
	@ls -lh $(BUILD_DIR)/dist

# Только текст описания релиза (без сборки образов).
release-notes:
	@scripts/release-notes.sh --tag "v$(VERSION)" --dist $(BUILD_DIR)/dist

# Проверка хостового интерфейса ./build.sh: таблица команд, меню, соответствие
# команд, которые зовёт CI, и существование make-целей.
build-script-test:
	@bash scripts/test-build-sh.sh

# Проверка загрузки собранного ISO: UEFI (OVMF) и BIOS (SeaBIOS) через El Torito.
iso-smoke: iso
	@QEMU="$(QEMU)" bash scripts/qemu-iso-smoke.sh

setup:
	@echo "==> Setting up boot image..."
	@mkdir -p $(BUILD_DIR)
	@rm -rf $(LIMINE_DIR)
	
	@echo "==> Downloading Limine precompiled binaries..."
	@wget -q "$(LIMINE_URL)"
	@if [ -n "$(LIMINE_SHA256)" ]; then \
		echo "$(LIMINE_SHA256)  limine-binary.tar.xz" | sha256sum -c -; \
	fi
	@tar -xf limine-binary.tar.xz
	@mv limine-binary $(LIMINE_DIR)
	@rm limine-binary.tar.xz

	@if [ ! -f "OVMF.fd" ]; then \
		echo "==> Downloading UEFI BIOS (OVMF)..."; \
		wget -q "$(OVMF_URL)" -O OVMF.fd; \
		if [ -n "$(OVMF_SHA256)" ]; then \
			echo "$(OVMF_SHA256)  OVMF.fd" | sha256sum -c -; \
		fi; \
	fi

	@echo "==> Creating FAT32 disk image (64MB)..."
	@dd if=/dev/zero of=$(BUILD_DIR)/hdd.img bs=1M count=64 status=none
	@mkfs.fat -F 32 -n VIBRA $(BUILD_DIR)/hdd.img
	
	@echo "==> Copying bootloader files to disk image..."
	@mmd -i $(BUILD_DIR)/hdd.img ::/EFI ::/EFI/BOOT ::/limine
	@mcopy -i $(BUILD_DIR)/hdd.img $(LIMINE_DIR)/BOOTX64.EFI ::/EFI/BOOT/
	@mcopy -i $(BUILD_DIR)/hdd.img limine.conf ::/limine/
	
	@echo "==> Verifying disk contents:"
	@mdir -i $(BUILD_DIR)/hdd.img ::/
	@echo "==> Setup complete! Now run 'make build' to compile and install the kernel."

# Быстрое обновление только ядра (без пересборки)
install-kernel:
	@echo "==> Installing kernel to disk image..."
	@mcopy -o -i $(BUILD_DIR)/hdd.img $(shell pwd)/$(KERNEL_ELF) ::/kernel.elf
	@echo "==> Kernel installed!"

# Release-сборка: оптимизация + COM1 выключен.
# Обёртки над build/kernel с RELEASE=1 SERIAL_DEBUG=0 — без дублирования
# флагов cargo (раньше --release/--no-default-features были прописаны здесь
# жёстко, а kernel: собирал debug-профиль при RELEASE=1).
run-release: build-release
	@echo "==> Starting QEMU (release, no serial shell)..."
	$(QEMU_ENV) $(QEMU) -m 256M -serial none -monitor none -drive if=pflash,format=raw,file=OVMF.fd,readonly=on \
	         -drive file=$(BUILD_DIR)/hdd.img,format=raw -M q35

build-release:
	@$(MAKE) RELEASE=1 SERIAL_DEBUG=0 build
	@echo "==> Release kernel built and installed!"

run: build
	@echo "==> Starting QEMU..."
	$(QEMU_ENV) $(QEMU) $(QEMU_FLAGS)

# QEMU с сетью (e1000 + SSH на порт 2222)
qemu-net: build
	@echo "==> Starting QEMU with networking (e1000, SSH on port 2222)..."
	$(QEMU_ENV) $(QEMU) $(QEMU_FLAGS)

run-usb: build
	@echo "==> Starting QEMU with USB devices (xHCI keyboard/mouse)..."
	$(QEMU_ENV) $(QEMU) $(QEMU_FLAGS) $(USB_FLAGS)

run-serial-tcp: build
	@echo "==> Starting QEMU with serial over TCP (port $(SERIAL_PORT))"
	@echo "Connect with: telnet localhost $(SERIAL_PORT)  OR  socat -,raw,echo=0 TCP:localhost:$(SERIAL_PORT)"
	$(MAKE) SERIAL_MODE=tcp run

run-serial-file: build
	@echo "==> Starting QEMU with serial logged to $(SERIAL_FILE)"
	$(MAKE) SERIAL_MODE=file run

run-bios-usb: iso
	@echo "==> Starting QEMU (SeaBIOS) with USB devices..."
	$(QEMU_ENV) $(QEMU) $(QEMU_FLAGS) $(USB_FLAGS) -cdrom $(ISO_IMAGE) -M q35 -display none

run-iso-usb: iso
	@echo "==> Starting QEMU (UEFI) with USB devices..."
	$(QEMU_ENV) $(QEMU) $(QEMU_FLAGS) $(USB_FLAGS) -cdrom $(ISO_IMAGE) -drive if=pflash,format=raw,file=OVMF.fd,readonly=on -M q35 -display none

clean:
	$(CARGO) clean
	rm -rf $(BUILD_DIR) $(LIMINE_DIR) OVMF.fd limine-binary.tar.xz

.PHONY: deps-ubuntu
deps-ubuntu:
	@echo "==> Installing common dependencies on Debian/Ubuntu (requires sudo)"
	@sudo apt update && sudo apt install -y qemu-system-x86 mtools dosfstools xorriso wget mtools mtools

# === ISO image для реального железа ===
# Собирает гибридный ISO (BIOS El Torito + UEFI) с Limine, ядром и конфигом.
# Записывается на USB/CD-R для запуска на реальном PC.
#
# Зависит только от `kernel`: hdd.img для ISO не нужен.
iso: kernel
	@echo "==> Creating ISO image..."
	@mkdir -p $(BUILD_DIR)
	@rm -rf $(BUILD_DIR)/iso_root
	@mkdir -p $(BUILD_DIR)/iso_root/limine
	@mkdir -p $(BUILD_DIR)/iso_root/EFI/BOOT

	@echo "==> Copying kernel to ISO root..."
	@cp $(KERNEL_ELF) $(BUILD_DIR)/iso_root/kernel.elf

	@echo "==> Copying Limine config..."
	@cp limine.conf $(BUILD_DIR)/iso_root/limine/

	@echo "==> Copying Limine bootloaders (UEFI + BIOS CD)..."
	@cp $(LIMINE_DIR)/BOOTX64.EFI $(BUILD_DIR)/iso_root/EFI/BOOT/
	@cp $(LIMINE_DIR)/limine-bios-cd.bin $(BUILD_DIR)/iso_root/limine/
	@cp $(LIMINE_DIR)/limine-uefi-cd.bin $(BUILD_DIR)/iso_root/limine/
	@cp $(LIMINE_DIR)/limine-bios.sys $(BUILD_DIR)/iso_root/limine/

	@echo "==> Creating bootable ISO with xorriso..."
	xorriso -as mkisofs \
		-b limine/limine-bios-cd.bin \
		-no-emul-boot \
		-boot-load-size 4 \
		-boot-info-table \
		--efi-boot limine/limine-uefi-cd.bin \
		-efi-boot-part \
		--efi-boot-image \
		--protective-msdos-label \
		-o $(ISO_IMAGE) \
		$(BUILD_DIR)/iso_root

	@echo "==> Installing Limine BIOS bootloader (hybrid MBR)..."
	@if [ ! -x $(LIMINE_DIR)/limine ]; then \
		echo "    building limine host tool from limine.c"; \
		cc -O2 -o $(LIMINE_DIR)/limine $(LIMINE_DIR)/limine.c; \
	fi
	@$(LIMINE_DIR)/limine bios-install $(ISO_IMAGE)

	@ln -sf $(notdir $(ISO_IMAGE)) $(BUILD_DIR)/vibra.iso
	@echo "==> ISO image created: $(ISO_IMAGE)"
	@ls -lh $(ISO_IMAGE)
	@echo ""
	@echo "==> Write to USB with Ventoy: just copy .iso to Ventoy USB drive"
	@echo "==> Or burn: sudo dd if=$(ISO_IMAGE) of=/dev/sdX bs=4M status=progress"

# ISO с release-ядром: оптимизация + COM1 полностью выключен.
# Эквивалент `make RELEASE=1 SERIAL_DEBUG=0 iso`; отдельный таргет нужен,
# чтобы release-ISO собиралась одной командой без запоминания переменных.
iso-release:
	@$(MAKE) RELEASE=1 SERIAL_DEBUG=0 iso ISO_IMAGE=$(RELEASE_ISO_IMAGE)

run-iso: iso
	@echo "==> Starting QEMU with ISO..."
	$(QEMU_ENV) $(QEMU) -m 512M -serial stdio -monitor none \
		-cdrom $(ISO_IMAGE) \
		-drive if=pflash,format=raw,file=OVMF.fd,readonly=on \
		-M q35 -display none

run-bios: iso
	@echo "==> Starting QEMU with ISO via SeaBIOS..."
	$(QEMU_ENV) $(QEMU) -m 512M -serial stdio -monitor none \
		-cdrom $(ISO_IMAGE) \
		-M q35 -display none

qemu-usb: build
	@echo "==> Starting QEMU with xHCI USB keyboard/mouse..."
	$(QEMU_ENV) $(QEMU) $(QEMU_FLAGS) \
		-device nec-usb-xhci,id=xhci \
		-device usb-kbd,bus=xhci.0 \
		-device usb-mouse,bus=xhci.0

# === USB flash image для реального железа ===
# Создаёт GPT-размеченный FAT32 образ с Limine (BIOS + UEFI).
# Записывается на USB: sudo dd if=build/vibra-usb.img of=/dev/sdX bs=4M status=progress

USB_SIZE_MB ?= 128
UEFI_USB_OVERWRITE ?= 0

usb: build
	@echo "==> Creating USB image ($(USB_SIZE_MB)MB)..."
	@mkdir -p $(BUILD_DIR)
	@rm -f $(USB_IMG)
	@dd if=/dev/zero of=$(USB_IMG) bs=1M count=$(USB_SIZE_MB) status=none

	@echo "==> Creating MBR partition + FAT32..."
	@printf 'o\nn\np\n1\n\n\na\nt\nc\nw\n' | fdisk $(USB_IMG) > /dev/null 2>&1 || true
	@PART_SECTORS=$$(( $(USB_SIZE_MB) * 2048 - 2048 )); \
	dd if=/dev/zero of=$(BUILD_DIR)/usb_part.img bs=512 count=$$PART_SECTORS status=none; \
	mkfs.fat -F 32 -n VIBRA $(BUILD_DIR)/usb_part.img; \
	dd if=$(BUILD_DIR)/usb_part.img of=$(USB_IMG) bs=512 seek=2048 conv=notrunc status=none; \
	rm -f $(BUILD_DIR)/usb_part.img

	@echo "==> Copying files to partition..."
	@mmd -i $(USB_IMG)@@1048576 ::/EFI ::/EFI/BOOT ::/limine
	@mcopy -i $(USB_IMG)@@1048576 $(KERNEL_ELF) ::/kernel.elf
	@mcopy -i $(USB_IMG)@@1048576 limine.conf ::/limine/
	@mcopy -i $(USB_IMG)@@1048576 $(LIMINE_DIR)/BOOTX64.EFI ::/EFI/BOOT/

	@echo "==> Installing Limine BIOS bootloader..."
	@$(LIMINE_DIR)/limine bios-install $(USB_IMG) 1 --force

	@echo ""
	@ln -sf $(notdir $(USB_IMG)) $(BUILD_DIR)/vibra-usb.img
	@echo "==> USB image ready: $(USB_IMG)"
	@ls -lh $(USB_IMG)
	@echo ""
	@echo "==> Flash: sudo dd if=$(USB_IMG) of=/dev/sdX bs=4M status=progress"
	@echo "==> ThinkPad T450: Disable Secure Boot in BIOS!"

# UEFI-only GPT image with a standards-compliant EFI System Partition.
uefi-usb:
	$(CARGO) build -p vibra-kernel $(CARGO_FEATURES) $(CARGO_PROFILE) -Z build-std=core,alloc,compiler_builtins -Z build-std-features
	@UEFI_USB_OVERWRITE="$(UEFI_USB_OVERWRITE)" USB_SIZE_MB="$(USB_SIZE_MB)" \
		UEFI_USB_IMAGE="$(UEFI_IMG)" KERNEL_ELF="$(KERNEL_ELF)" bash scripts/build-uefi-usb.sh
	@ln -sf $(notdir $(UEFI_IMG)) $(BUILD_DIR)/vibra-uefi.img


# === Boot-лог на выделенном томе VIBRALOG ===
#
# Ядро пишет кольцевой boot-лог в /VIBRA.LOG на FAT32-раздел с меткой
# VIBRALOG при явном log=vibralog в limine-debug.conf.

# Минимальный FAT32 — 33 МиБ; держим запас, но не раздуваем ISO.
LOG_PARTITION_MB ?= 48
KERNEL_PARTITION_MB ?= 40
DEBUG_ESP_MB ?= 64
USB_DEBUG_SIZE_MB ?= 256
USB_DEBUG_ESP_MB ?= 64
USB_DEBUG_KERNEL_MB ?= 64

# Совместимость со старыми сценариями. Политику задаёт командная строка Limine.
boot-log-kernel: kernel

# End-to-end: USB-накопитель с разделом VIBRALOG, проверка содержимого лога.
.PHONY: boot-log-test boot-log-readonly-test
boot-log-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-boot-log-test.sh

boot-log-readonly-test: build
	@VIBRALOG_TEST_MODE=ro-boot QEMU="$(QEMU)" bash scripts/qemu-boot-log-test.sh
	@VIBRALOG_TEST_MODE=ro-shell QEMU="$(QEMU)" bash scripts/qemu-boot-log-test.sh

# USB-накопитель через VFS: mount fat32, ls, cat, запись (`cp`).
usb-storage-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-usb-storage-test.sh

# GPT-образ флешки: загрузочная ESP + VIBRA + VIBRALOG.
usb-debug: boot-log-kernel
	@USB_DEBUG_SIZE_MB="$(USB_DEBUG_SIZE_MB)" USB_DEBUG_ESP_MB="$(USB_DEBUG_ESP_MB)" \
		USB_DEBUG_KERNEL_MB="$(USB_DEBUG_KERNEL_MB)" \
		KERNEL_ELF="$(KERNEL_ELF)" USB_DEBUG_IMAGE="$(USB_DEBUG_IMG)" bash scripts/build-usb-debug.sh
	@python3 scripts/check-debug-boot-image.py "$(USB_DEBUG_IMG)" "$(KERNEL_ELF)" limine-debug.conf
	@ln -sf $(notdir $(USB_DEBUG_IMG)) $(BUILD_DIR)/vibra-usb-debug.img

# Создаёт установочный UEFI USB image как файл; никакие физические диски не пишет.
install-usb-image: boot-log-kernel
	@USB_DEBUG_SIZE_MB="$(USB_DEBUG_SIZE_MB)" USB_DEBUG_ESP_MB="$(USB_DEBUG_ESP_MB)" \
		USB_DEBUG_KERNEL_MB="$(USB_DEBUG_KERNEL_MB)" KERNEL_ELF="$(KERNEL_ELF)" \
		bash scripts/build-installer-image.sh "$(abspath $(INSTALL_USB_IMAGE))"

# Compact UEFI-only installer ISO: release kernel, RAM-only logs, no VIBRALOG.
install-iso:
	@$(MAKE) RELEASE=1 SERIAL_DEBUG=0 kernel
	@KERNEL_ELF="$(abspath target/$(TARGET)/release/$(KERNEL_NAME))" \
		LIMINE_DIR="$(abspath $(LIMINE_DIR))" \
		bash scripts/build-install-iso.sh "$(abspath $(INSTALL_ISO_IMAGE))"

# Explicitly writes the built image to a physical whole-disk device.
install-to-disk: install-usb-image
	@test -n "$(INSTALL_TARGET)" || { echo "Usage: make install-to-disk INSTALL_TARGET=/dev/sdX" >&2; exit 2; }
	@bash scripts/install-to-disk.sh "$(abspath $(INSTALL_USB_IMAGE))" "$(INSTALL_TARGET)"

# Гибридный ISO (UEFI+BIOS) + приложенный раздел VIBRALOG (xorriso).
#
# Загрузка: UEFI — с CD и с флешки (ESP внутри GPT); BIOS — только по El Torito
# (CD). Гибридный MBR для BIOS-загрузки с флешки не ставится: limine bios-install
# требует отдельный BIOS boot partition, а GPT уже занят ESP и VIBRALOG.
# Для флешки на реальном железе есть `make usb-debug`.
iso-debug: boot-log-kernel
	@echo "==> Creating debug ISO with VIBRALOG partition..."
	@mkdir -p $(BUILD_DIR)
	@rm -rf $(BUILD_DIR)/iso_debug_root
	@mkdir -p $(BUILD_DIR)/iso_debug_root/limine
	@mkdir -p $(BUILD_DIR)/iso_debug_root/EFI/BOOT
	@cp $(KERNEL_ELF) $(BUILD_DIR)/iso_debug_root/kernel.elf
	@cp limine-debug.conf $(BUILD_DIR)/iso_debug_root/limine/limine.conf
	@cp $(LIMINE_DIR)/BOOTX64.EFI $(BUILD_DIR)/iso_debug_root/EFI/BOOT/
	@cp $(LIMINE_DIR)/limine-bios-cd.bin $(BUILD_DIR)/iso_debug_root/limine/
# The El Torito EFI image is also the USB-visible ESP. Keep a complete boot
# payload there so firmware does not need to expose a second FAT volume.
	@KERNEL_ELF="$(KERNEL_ELF)" LIMINE_DIR="$(LIMINE_DIR)" \
		bash scripts/build-debug-esp.sh $(BUILD_DIR)/iso_debug_root/limine/limine-uefi-cd.bin "$(DEBUG_ESP_MB)"
# Без limine-bios.sys BIOS-ветка El Torito не находит stage2 — образ грузится
# только через UEFI. Файл должен лежать внутри ISO рядом с limine-bios-cd.bin.
	@cp $(LIMINE_DIR)/limine-bios.sys $(BUILD_DIR)/iso_debug_root/limine/
	@echo "==> Building VIBRA kernel partition ($(KERNEL_PARTITION_MB)MB)"
	@dd if=/dev/zero of=$(BUILD_DIR)/kernel-partition.img bs=1M count=$(KERNEL_PARTITION_MB) status=none
	@mkfs.fat -F 32 -n VIBRA $(BUILD_DIR)/kernel-partition.img >/dev/null
	@mcopy -i $(BUILD_DIR)/kernel-partition.img $(KERNEL_ELF) ::/kernel.elf
	@mcopy -i $(BUILD_DIR)/kernel-partition.img limine-debug.conf ::/limine.conf
# Keep xorriso's automatic EFI load size (0 beyond 65535 sectors). Forcing
# four sectors would truncate the El Torito partition view used by OVMF.
	@LOG_IMG=$$(bash scripts/build-log-partition.sh "$(LOG_PARTITION_MB)" "$(BUILD_DIR)/log-partition.img"); \
	xorriso -as mkisofs \
		-b limine/limine-bios-cd.bin -no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot limine/limine-uefi-cd.bin -efi-boot-part --efi-boot-image \
		--protective-msdos-label \
		-append_partition 2 0x0c "$(BUILD_DIR)/kernel-partition.img" \
		-append_partition 3 0x0c "$$LOG_IMG" \
		-o $(DEBUG_ISO_IMAGE) $(BUILD_DIR)/iso_debug_root
	@python3 scripts/check-debug-boot-image.py "$(DEBUG_ISO_IMAGE)" "$(KERNEL_ELF)" limine-debug.conf
# Гибридный MBR (limine bios-install) здесь не ставим: у образа GPT
# (EFI-раздел + добавленный VIBRALOG), и limine требует отдельный BIOS boot
# partition. Для загрузки с CD достаточно El Torito (`-b limine-bios-cd.bin`
# + limine-bios.sys внутри ISO) — именно так грузится SeaBIOS.
	@ln -sf $(notdir $(DEBUG_ISO_IMAGE)) $(BUILD_DIR)/vibra-debug.iso
	@echo "==> debug ISO: $(DEBUG_ISO_IMAGE)"
	@echo "    partition 2 = VIBRA (kernel, $(KERNEL_PARTITION_MB)MB)"
	@echo "    partition 3 = VIBRALOG ($(LOG_PARTITION_MB)MB)"
	@ls -lh $(DEBUG_ISO_IMAGE)

# USB-клавиатура на UHCI (low-speed, как на чипсетах Intel/AMD).
uhci-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-uhci-keyboard-test.sh

# Проверка vktst/top/free/tree через serial.
vktst-test: build
	@QEMU="$(QEMU)" bash scripts/qemu-vktst-test.sh

# Три раздела debug-образа + запись boot-лога в VIBRALOG.
debug-image-test: usb-debug
	@bash scripts/qemu-debug-image-test.sh "$(USB_DEBUG_IMG)"

# То же для debug ISO, записанного на USB (QEMU подключает его как диск).
# Debug-образ без serial: скорость как у release, но с разделом VIBRALOG,
# поэтому диагностика на железе остаётся.
iso-debug-noserial:
	@$(MAKE) SERIAL_DEBUG=0 iso-debug DEBUG_ISO_IMAGE=$(NOSERIAL_ISO_IMAGE)
	@ln -sf $(notdir $(NOSERIAL_ISO_IMAGE)) $(BUILD_DIR)/vibra-debug-noserial.iso

# End-to-end validation of the exact no-serial ISO and its persisted VIBRALOG.
iso-debug-noserial-test: iso-debug-noserial
	@bash scripts/iso-debug-noserial-test.sh "$(NOSERIAL_ISO_IMAGE)"

usb-debug-noserial:
	@$(MAKE) SERIAL_DEBUG=0 usb-debug USB_DEBUG_IMG=$(NOSERIAL_USB_IMAGE)
	@ln -sf $(notdir $(NOSERIAL_USB_IMAGE)) $(BUILD_DIR)/vibra-usb-debug-noserial.img

# Что выбрать на реальной машине:
#   vibra-debug_*        — есть COM-порт и нужен полный serial-лог;
#   vibra-debug-noserial — serial нет или важна скорость вывода (каждый
#                          символ в COM1 стоит ~87 мкс при 115200);
#   vibra-release_*      — только скорость, без раздела логов.
# Сам boot-лог в обоих debug-вариантах идёт в /VIBRA.LOG на разделе VIBRALOG.
debug-variants: iso-debug usb-debug iso-debug-noserial usb-debug-noserial

iso-debug-test: iso-debug
	@bash scripts/qemu-debug-image-test.sh "$(DEBUG_ISO_IMAGE)"
	@QEMU="$(QEMU)" python3 scripts/qemu-debug-boot-test.py "$(DEBUG_ISO_IMAGE)"

# Прочитать лог с образа/флешки без монтирования: make read-boot-log LOG_DEVICE=/dev/sdX
read-boot-log:
	@bash scripts/read-boot-log.sh "$(LOG_DEVICE)"

.PHONY: btrfs-test
btrfs-test: build
	@QEMU="$(QEMU)" python3 scripts/qemu-btrfs-test.py

.PHONY: write-test udp-test
write-test:
	@PATH="$$PATH:/usr/sbin" bash scripts/host-test.sh --lib fat_lfn_external_image -- --ignored

udp-test: build
	@python3 scripts/qemu-udp-test.py

.PHONY: install-test
install-test:
	@$(MAKE) kernel RELEASE=1 SERIAL_DEBUG=1
	@QEMU="$(QEMU)" python3 scripts/qemu-install-test.py

.PHONY: http-test
http-test:
	@$(MAKE) kernel RELEASE=1 SERIAL_DEBUG=1
	@QEMU="$(QEMU)" python3 scripts/qemu-http-test.py

.PHONY: ssh-test
ssh-test:
	@$(MAKE) kernel RELEASE=1 SERIAL_DEBUG=1
	@QEMU="$(QEMU)" python3 scripts/qemu-ssh-test.py

.PHONY: ssh-noserial-test
ssh-noserial-test:
	@$(MAKE) kernel RELEASE=1 SERIAL_DEBUG=0
	@QEMU="$(QEMU)" python3 scripts/qemu-ssh-noserial-test.py

# Diagnostic UEFI stick with RAM logging and a known, unaligned test file.
FIELD_IMG ?= $(BUILD_DIR)/vibra-field-$(shell git rev-parse --short HEAD).img
.PHONY: field-image field-test
field-image:
	@$(MAKE) kernel RELEASE=1 SERIAL_DEBUG=0
	@FIELD_CHECK=1 UEFI_USB_OVERWRITE=0 USB_SIZE_MB=128 UEFI_USB_IMAGE="$(FIELD_IMG)" \
		KERNEL_ELF=target/$(TARGET)/release/$(KERNEL_NAME) bash scripts/build-uefi-usb.sh

field-test:
	@QEMU="$(QEMU)" python3 scripts/qemu-field-test.py "$(FIELD_IMG)"

.PHONY: netlog-test
netlog-test:
	@$(MAKE) kernel RELEASE=1 SERIAL_DEBUG=1
	@QEMU="$(QEMU)" python3 scripts/qemu-netlog-test.py

.PHONY: virtio-net-test
virtio-net-test:
	@$(MAKE) kernel RELEASE=1 SERIAL_DEBUG=1
	@QEMU="$(QEMU)" python3 scripts/qemu-virtio-net-test.py

.PHONY: icmp-recv-test
icmp-recv-test:
	@$(MAKE) kernel RELEASE=1 SERIAL_DEBUG=1
	@QEMU="$(QEMU)" python3 scripts/qemu-icmp-recv-test.py

HYBRID_USB_ISO ?= $(BUILD_DIR)/vibra-debug-noserial.iso
.PHONY: hybrid-usb-probe-test
hybrid-usb-probe-test:
	@$(MAKE) kernel RELEASE=1 SERIAL_DEBUG=1
	@QEMU="$(QEMU)" python3 scripts/qemu-hybrid-usb-probe-test.py "$(HYBRID_USB_ISO)"
