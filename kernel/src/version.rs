/// Централизованное хранилище версии Vibra Kernel.
/// Меняй KERNEL_VERSION вместе с package.version в kernel/Cargo.toml.
/// Правила обновления приведены в AGENTS.md и docs/release.md.

/// Версия ядра
pub const KERNEL_VERSION: &str = "0.2.2";

/// Кодовое название ядра
pub const KERNEL_CODENAME: &str = "Filesystem Integration Dev";

/// Автор проекта
pub const AUTHOR: &str = "onex01";

/// Год создания
pub const YEAR: &str = "2026";

/// Лицензия
pub const LICENSE: &str = "MIT";

/// Описание проекта
pub const DESCRIPTION: &str = "An experimental Rust kernel for x86_64.";

/// Архитектура
pub const ARCHITECTURE: &str = "x86_64";

/// Дата сборки (UTC, `YYYY-MM-DD`), задаётся `kernel/build.rs`.
pub const BUILD_DATE: &str = env!("VIBRA_BUILD_DATE");
pub const BUILD_TIME: &str = env!("VIBRA_BUILD_TIME");

/// Короткий git commit сборки.
pub const GIT_COMMIT: &str = env!("VIBRA_GIT_COMMIT");
pub const GIT_STATE: &str = env!("VIBRA_GIT_STATE");

/// Профиль сборки: `debug` или `release`.
pub const BUILD_PROFILE: &str = env!("VIBRA_BUILD_PROFILE");
