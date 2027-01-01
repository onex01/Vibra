---
name: Vibra Release
description: Prepare a Vibra release — version bump, changelog, artifact naming, tags, GitHub Release workflow and verification.
---

# Vibra Release

## Version sources

- `kernel/src/version.rs` — `KERNEL_VERSION`, `KERNEL_CODENAME` (single source).
- `kernel/Cargo.toml` — must match.
- `kernel/build.rs` — injects `BUILD_DATE`, `GIT_COMMIT`, `BUILD_PROFILE`.
- `Makefile` reads `KERNEL_VERSION` from `version.rs` for artifact names.

Follow `AGENTS.md` and `docs/release.md`. For each completed, verified kernel
behavior task, the integrating agent increments the stable patch in the same
commit. Documentation/test/tool-only tasks may keep the kernel version.
Minor and major changes require the project owner's explicit decision.
Subagents do not reserve or concurrently edit version numbers.

Use `python3 scripts/version.py bump` for the next stable patch or `set VERSION`
for an explicit assignment. Regenerate Cargo.lock through Cargo. Only
version.rs and kernel/Cargo.toml are authoritative. Makefile and build.rs
consume the version and do not need edits for a bump. Preserve the codename
unless separately requested. Avoid duplicating the current version in docs.
Run `make version-check` and, before a kernel behavior commit,
`make task-version-check`. The latter compares with HEAD by default, and
`VERSION_BASE=HEAD^` checks an already-created commit.

## Artifacts

```text
vibra_<DATE>_<VERSION>.iso
vibra-release_<DATE>_<VERSION>.iso
vibra-debug_<DATE>_<VERSION>.iso
vibra-uefi_<DATE>_<VERSION>.img
vibra-usb_<DATE>_<VERSION>.img
vibra-usb-debug_<DATE>_<VERSION>.img
```

Date is UTC `YYYY-MM-DD`. Stable symlinks without a date are created for
scripts. `SOURCE_DATE_EPOCH` pins the date for reproducible builds.

## Checklist

```sh
# 1. version + changelog + docs
python3 scripts/version.py bump
cargo +nightly metadata --offline --format-version 1 > /dev/null
make task-version-check
# Update CHANGELOG.md and documentation affected by the task.

# 2. verify
./build.sh doctor
./build.sh setup
make check
./build.sh smoke
./build.sh fs-test
./build.sh vktst-test
./build.sh foreign-disk-test
./build.sh boot-log-test
./build.sh usb-storage-test
./build.sh debug-image-test
./build.sh iso-debug-test
./build.sh iso-release

# 3. Перед коммитом проверь состав и авторство из AGENTS.md.
git diff --cached --check
# External publication requires a separate owner request.
```

## GitHub Actions

`.github/workflows/release.yml` срабатывает также на push в `main` при
отсутствии тега. Для промежуточного коммита используй `[skip release]`.
Сверяй статус CI перед публикацией. Push, теги и публикация требуют отдельного
указания владельца. Обычный bump их не разрешает. Не отправляй все теги сразу.
The workflow builds release/debug ISO, UEFI/USB images, tests debug
images in QEMU, writes `dist/SHA256SUMS`, and publishes a GitHub Release
with generated notes. `permissions: contents: write` is required.

Do not tag a release when tests are red: push commits if needed, but leave
the tag for a green run.

## Scope guard

Do not claim hardware support based on QEMU. Note ext2/3/4 and NTFS as
read-only, and SMP as not enabled, in the release notes.
