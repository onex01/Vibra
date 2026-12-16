// edit — полноэкранный текстовый редактор в духе nano.
//
// Раньше это была заготовка: файл целиком (не больше 2 КиБ) печатался в
// поток, а «редактирование» сводилось к стиранию последней строки
// backspace-последовательностями. Ни курсора, ни прокрутки, ни сохранения
// по требованию не было.
//
// В буфере хранится исходный UTF-8, включая BOM и переводы строк. Курсор —
// байтовое смещение на границе символов. CRLF считается одним переводом строки.
//
// Управление (как в nano):
//   стрелки, Home/End      — движение (Home/End = Ctrl+A / Ctrl+E)
//   Ctrl+Y / Ctrl+V        — страница вверх / вниз
//   Ctrl+O                 — сохранить
//   Ctrl+X                 — выход (повторно — отбросить изменения)
//   Ctrl+K                 — удалить строку
//   Ctrl+D                 — удалить символ под курсором
//   Tab                    — отступ (4 пробела)
//
// Что важно для железа: экран перерисовывается только при изменении
// состояния, а не по таймеру — иначе на uncached-фреймбуфере редактор
// съедал бы всё время.

use super::CmdResult;
use crate::framebuffer::{Console, COLOR_CYAN, COLOR_DARK_GRAY, COLOR_RED, COLOR_YELLOW};
use crate::fs::{self, FileType, FsError, Permissions};
use crate::keyboard::{self, Key};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Предел на размер файла: редактор держит содержимое в куче целиком.
const MAX_FILE: usize = 256 * 1024;

pub fn run(args: &[&str], console: &mut Console) -> CmdResult {
    let [name] = args else {
        console.print_colored("Usage: edit <filename>\n", COLOR_RED);
        console.print_colored(
            "  full-screen editor: arrows, Ctrl+O save, Ctrl+X exit\n",
            COLOR_DARK_GRAY,
        );
        return CmdResult::Ok;
    };

    let path = fs::resolve_path(&fs::get_current_dir(), name);
    let mut editor = match Editor::open(path) {
        Ok(editor) => editor,
        Err(error) => {
            console.print_colored(&format!("edit: {}: {}\n", name, error), COLOR_RED);
            return CmdResult::Ok;
        }
    };
    editor.run_loop(console);

    // Полноэкранная программа обязана вернуть экран в нормальное состояние:
    // иначе приглашение печатается в той же строке, где остался курсор, и
    // накладывается на последний текст файла.
    console.clear();

    CmdResult::Ok
}

/// `open_file` у некоторых драйверов сам читает данные. Лимит проверяем до
/// открытия, затем сверяем размер с дескриптором и фактическим концом файла.
fn read_text(path: &str, size: usize) -> Result<String, String> {
    if size > MAX_FILE {
        return Err(format!("file too large (limit {} KiB)", MAX_FILE / 1024));
    }
    let mut file = fs::open_file(path).map_err(|e| format!("open failed: {}", e))?;
    if file.size() != size {
        return Err(String::from("read failed: file size mismatch"));
    }

    const CHUNK: usize = 16 * 1024;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| String::from("out of memory"))?;
    bytes.resize(size, 0);
    let read_error = |e| format!("read failed: {}", e);
    // poll_cancel возвращает обычную клавишу в очередь keyboard. Следующий
    // опрос мог бы переставить её в конец. Откладываем максимум одну клавишу
    // на порцию (всего до 16), а затем возвращаем их по порядку даже при ошибке.
    let mut pending = Vec::new();
    let result = bytes.chunks_mut(CHUNK).try_for_each(|chunk| {
        if crate::poll_cancel() {
            return Err(String::from("cancelled"));
        }
        match keyboard::poll_key() {
            Some(Key::Char('\x03' | '\x1A')) => return Err(String::from("cancelled")),
            Some(key) => pending.push(key),
            None => {}
        }
        let mut pos = 0;
        while pos < chunk.len() {
            let n = file.read(&mut chunk[pos..]).map_err(read_error)?;
            if n == 0 || n > chunk.len() - pos {
                return Err(String::from("read failed: incomplete file"));
            }
            pos += n;
        }
        Ok(())
    });
    for key in pending {
        keyboard::push_back(key);
    }
    result?;
    if file.read(&mut [0]).map_err(read_error)? != 0 {
        return Err(String::from("read failed: file size mismatch"));
    }
    file.close().map_err(read_error)?;

    let unsupported = || String::from("binary or unsupported text (expected UTF-8)");
    let text = String::from_utf8(bytes).map_err(|_| unsupported())?;
    if text
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\t' | '\n' | '\r'))
    {
        return Err(unsupported());
    }
    Ok(text)
}

enum WriteAccess {
    Unknown,
    Saved,
    ReadOnly(FsError),
    DeniedOnSave,
}

impl WriteAccess {
    /// Не открываем файл на запись для проверки и не считаем наличие бита
    /// записи гарантией: VFS и драйвер проверят доступ при сохранении.
    fn check(path: &str, permissions: Permissions, existing: bool) -> Self {
        let (handle, local, readonly) = {
            let mounts = fs::get_vfs_manager().mount_table.lock();
            let Some((index, local)) = mounts.find_fs(path) else {
                return Self::Unknown;
            };
            let mount = mounts.get(index);
            (mount.fs.clone(), local, mount.readonly)
        };
        if readonly {
            return Self::ReadOnly(FsError::ReadOnly);
        }
        if permissions.to_octal() & 0o222 == 0 {
            return Self::ReadOnly(FsError::PermissionDenied);
        }
        // FAT32 не передаёт атрибут read-only в stat. Его проверка источника
        // перемещения читает этот атрибут; NotSupported (например, LFN) и
        // остальные результаты ничего не говорят о возможности сохранения.
        if existing && handle.with(|fs| fs.check_move_source(&local)) == Err(FsError::ReadOnly) {
            return Self::ReadOnly(FsError::ReadOnly);
        }
        Self::Unknown
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Unknown => "WRITE ACCESS UNKNOWN",
            Self::Saved => "",
            Self::ReadOnly(_) => "READ ONLY",
            Self::DeniedOnSave => "READ ONLY (save denied)",
        }
    }
}

struct Editor {
    path: String,
    /// До первого успешного сохранения допустимо только создание без замены.
    new_file: bool,
    write_access: WriteAccess,
    text: String,
    /// Начало текста после необязательного UTF-8 BOM.
    start: usize,
    newline: &'static str,
    /// Байтовое смещение курсора.
    cursor: usize,
    /// Первая видимая строка (вертикальная прокрутка).
    top: usize,
    /// Горизонтальная прокрутка в колонках.
    left: usize,
    modified: bool,
    status: String,
}

impl Editor {
    fn open(path: String) -> Result<Self, String> {
        let (text, new_file, permissions) = match fs::vfs_stat(&path) {
            Ok(meta) if meta.file_type == FileType::File => {
                (read_text(&path, meta.size)?, false, meta.permissions)
            }
            Ok(_) => return Err(String::from("not a regular file")),
            Err(FsError::NotFound) => {
                // NotFound бывает и у промежуточного каталога. Открываем пустой
                // буфер только после проверки родителя, без записи на диск.
                let parent = match path.rsplit_once('/') {
                    Some(("", _)) | None => "/",
                    Some((parent, _)) => parent,
                };
                let meta = fs::vfs_stat(parent).map_err(|e| format!("{}: {}", parent, e))?;
                if meta.file_type != FileType::Directory {
                    return Err(format!("{}: not a directory", parent));
                }
                (String::new(), true, meta.permissions)
            }
            Err(e) => return Err(format!("stat failed: {}", e)),
        };

        // В файлах с LF и CRLF сохраняем каждый исходный разделитель. Enter
        // повторяет первый из них. Поддерживаем также файлы только с CR.
        let newline = if let Some(first) = text.find('\n') {
            if text
                .match_indices('\r')
                .any(|(i, _)| text.as_bytes().get(i + 1) != Some(&b'\n'))
            {
                return Err(String::from("unsupported mix of CR and LF line endings"));
            }
            if text[..first].ends_with('\r') {
                "\r\n"
            } else {
                "\n"
            }
        } else if text.contains('\r') {
            "\r"
        } else {
            "\n"
        };
        let start = if text.starts_with('\u{feff}') {
            '\u{feff}'.len_utf8()
        } else {
            0
        };
        let write_access = WriteAccess::check(&path, permissions, !new_file);
        Ok(Self {
            path,
            new_file,
            write_access,
            text,
            start,
            newline,
            cursor: start,
            top: 0,
            left: 0,
            modified: false,
            status: String::from(if new_file {
                "New file  Ctrl+O save  Ctrl+X exit"
            } else {
                "Ctrl+O save  Ctrl+X exit  Ctrl+K delete line"
            }),
        })
    }

    // ----- работа со строками -----

    fn separator(&self) -> char {
        if self.newline == "\r" {
            '\r'
        } else {
            '\n'
        }
    }

    fn previous(&self, pos: usize) -> usize {
        if self.text[..pos].ends_with("\r\n") {
            return pos - 2;
        }
        pos - self.text[self.start..pos]
            .chars()
            .next_back()
            .map_or(0, char::len_utf8)
    }

    fn next(&self, pos: usize) -> usize {
        if self.text[pos..].starts_with("\r\n") {
            return pos + 2;
        }
        pos + self.text[pos..].chars().next().map_or(0, char::len_utf8)
    }

    fn line_start(&self, pos: usize) -> usize {
        self.text[self.start..pos]
            .rfind(self.separator())
            .map_or(self.start, |i| self.start + i + 1)
    }

    fn line_end(&self, pos: usize) -> usize {
        self.text[pos..]
            .find(self.separator())
            .map_or(self.text.len(), |i| self.previous(pos + i + 1))
    }

    // ----- редактирование -----

    /// Одна клавиша вставляет либо все байты (Tab, CRLF, UTF-8), либо ничего.
    fn insert_str(&mut self, text: &str) {
        if text.len() > MAX_FILE - self.text.len() {
            self.status = String::from("buffer is full");
            return;
        }
        if self.text.try_reserve(text.len()).is_err() {
            self.status = String::from("out of memory");
            return;
        }
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.modified = true;
    }

    fn delete(&mut self, start: usize, end: usize) {
        if start < end {
            self.text.replace_range(start..end, "");
            self.cursor = start;
            self.modified = true;
        }
    }

    /// Удалить текущую строку целиком (Ctrl+K).
    fn delete_line(&mut self) {
        let mut start = self.line_start(self.cursor);
        let end = self.line_end(self.cursor);
        if end == self.text.len() {
            // Последняя строка: убираем и разделитель перед ней.
            start = self.previous(start);
        }
        self.delete(start, self.next(end));
    }

    /// Сместиться на `delta` строк, сохранив колонку.
    fn move_lines(&mut self, delta: isize) {
        let mut start = self.line_start(self.cursor);
        let col = self.text[start..self.cursor].chars().count();
        for _ in 0..delta.unsigned_abs() {
            if delta < 0 {
                start = self.line_start(self.previous(start));
            } else {
                let end = self.line_end(start);
                if end == self.text.len() {
                    break;
                }
                start = self.next(end);
            }
        }
        let end = self.line_end(start);
        self.cursor = self.text[start..end]
            .char_indices()
            .nth(col)
            .map_or(end, |(offset, _)| start + offset);
    }

    /// Ближайшая граница слова слева от курсора в текущей строке.
    fn word_left(&mut self) {
        let start = self.line_start(self.cursor);
        let mut in_word = false;
        for ch in self.text[start..self.cursor].chars().rev() {
            if ch.is_alphanumeric() || ch == '_' {
                in_word = true;
            } else if in_word {
                break;
            }
            self.cursor -= ch.len_utf8();
        }
    }

    /// Ближайшая граница слова справа от курсора.
    fn word_right(&mut self) {
        let end = self.line_end(self.cursor);
        let mut after_word = false;
        for ch in self.text[self.cursor..end].chars() {
            if ch.is_alphanumeric() || ch == '_' {
                if after_word {
                    break;
                }
            } else {
                after_word = true;
            }
            self.cursor += ch.len_utf8();
        }
    }

    fn save(&mut self) {
        if let WriteAccess::ReadOnly(error) = self.write_access {
            self.status = format!("save failed: {}", error);
            return;
        }
        if !self.new_file && !self.modified {
            self.status = String::from("unchanged");
            return;
        }
        let result = if self.new_file {
            fs::write_new_file(&self.path, self.text.as_bytes())
        } else {
            fs::write_file(&self.path, self.text.as_bytes())
        };
        self.status = match result {
            Ok(()) => format!("saved {} bytes", self.text.len()),
            // FAT уже опубликовала данные. Повторная запись не освободит
            // старую цепочку, а скрывать ошибку обслуживания тома нельзя.
            Err(FsError::CleanupFailed) => format!("warning: {}", FsError::CleanupFailed),
            Err(error) => {
                if matches!(error, FsError::ReadOnly | FsError::PermissionDenied) {
                    self.write_access = WriteAccess::DeniedOnSave;
                }
                self.status = format!("save failed: {}", error);
                return;
            }
        };
        self.write_access = WriteAccess::Saved;
        self.new_file = false;
        self.modified = false;
    }

    // ----- отрисовка -----

    /// Высота области текста.
    ///
    /// Путь, доступ на запись и сообщения занимают разные строки.
    fn text_rows(console: &Console) -> usize {
        console.fb_rows().saturating_sub(3).max(1)
    }

    fn draw(&mut self, console: &mut Console) {
        // Консоль отводит одну ячейку на char, а не на байт UTF-8.
        let separator = self.separator();
        let text = &self.text[self.start..];
        let line = self.text[self.start..self.cursor]
            .matches(separator)
            .count();
        let col = self.text[self.line_start(self.cursor)..self.cursor]
            .chars()
            .count();
        let rows = Self::text_rows(console);
        let cols = console.fb_cols().saturating_sub(1).max(1);

        // Держим курсор в видимой области.
        if line < self.top {
            self.top = line;
        } else if line >= self.top + rows {
            self.top = line + 1 - rows;
        }
        if col < self.left {
            self.left = col;
        } else if col >= self.left + cols {
            self.left = col + 1 - cols;
        }

        console.clear();

        let total = text.matches(separator).count() + 1;
        for (offset, row) in text.split(separator).skip(self.top).take(rows).enumerate() {
            console.set_cursor_position(0, offset);
            for ch in row
                .trim_end_matches('\r')
                .chars()
                .skip(self.left)
                .take(cols)
            {
                console.put_char(if ch == '\t' { ' ' } else { ch });
            }
        }

        let marker = if self.modified { "*" } else { "" };
        let info = format!(
            "{}{}/{} c{}  {}",
            marker,
            line + 1,
            total,
            col + 1,
            self.path
        );
        // На низком экране сначала жертвуем строкой с путём.
        let footer = [
            (self.status.as_str(), COLOR_YELLOW),
            (self.write_access.label(), COLOR_YELLOW),
            (info.as_str(), COLOR_CYAN),
        ];
        for (offset, (message, color)) in footer
            .into_iter()
            .take(console.fb_rows().saturating_sub(rows))
            .enumerate()
        {
            console.set_cursor_position(0, console.fb_rows() - 1 - offset);
            let end = message
                .char_indices()
                .nth(cols)
                .map_or(message.len(), |(i, _)| i);
            console.print_colored(&message[..end], color);
        }

        // Курсор — в текстовой области. Раньше здесь только выставлялась
        // позиция, но никто не рисовал подчёркивание: в редакторе не было
        // видно, где находится точка вставки.
        let screen_row = line.saturating_sub(self.top);
        let screen_col = col.saturating_sub(self.left).min(cols.saturating_sub(1));
        console.set_cursor_position(screen_col, screen_row);
        // draw() начинается с clear(), поэтому старый курсор уже затёрт:
        // достаточно нарисовать новый. Блочный, а не подчёркивание: под
        // символом точка вставки была не видна.
        console.reset_cursor_blink();
        console.draw_block_cursor();
    }

    fn run_loop(&mut self, console: &mut Console) {
        // Перерисовываем только после обработанной клавиши. Раньше `draw()`
        // вызывался на каждой итерации цикла опроса — то есть тысячи раз в
        // секунду; на uncached-фреймбуфере (ноутбук) это делало редактор
        // нерабочим. Пока клавиш нет, экран не меняется.
        self.draw(console);
        let mut confirm_exit = false;
        loop {
            // poll_cancel при загрузке мог отложить ввод COM1 в очередь
            // keyboard. Разбираем его до новых байтов с порта.
            let Some(key) = keyboard::poll_key().or_else(crate::serial::poll_key) else {
                console.update_cursor_blink();
                core::hint::spin_loop();
                continue;
            };

            self.status.clear();
            let discard = confirm_exit && key == Key::Char('\x18');
            confirm_exit = false;
            match key {
                Key::Char('\x18' | '\x1B' | '\x03' | '\x1A') => {
                    crate::reset_cancel();
                    if !self.modified || discard {
                        return;
                    }
                    // Ожидаем следующую клавишу в обычном цикле. Любая другая
                    // (в том числе Ctrl+O) снимает подтверждение и обрабатывается.
                    self.status = String::from("unsaved changes: Ctrl+X discard, Ctrl+O save");
                    confirm_exit = true;
                }
                Key::Char('\x0F') => self.save(),
                Key::Char('\x0B') => self.delete_line(),
                Key::Char('\x04') | Key::Delete => {
                    self.delete(self.cursor, self.next(self.cursor));
                }
                Key::Char('\x01') | Key::Home => self.cursor = self.line_start(self.cursor),
                Key::Char('\x05') | Key::End => self.cursor = self.line_end(self.cursor),
                Key::Char('\x19') | Key::PageUp => {
                    self.move_lines(-(Self::text_rows(console) as isize));
                }
                Key::Char('\x16') | Key::PageDown => {
                    self.move_lines(Self::text_rows(console) as isize)
                }
                Key::Char(ch) if !ch.is_control() => {
                    let mut buf = [0u8; 4];
                    self.insert_str(ch.encode_utf8(&mut buf));
                }
                Key::Enter => self.insert_str(self.newline),
                Key::Backspace => self.delete(self.previous(self.cursor), self.cursor),
                Key::Tab => self.insert_str("    "),
                Key::Left => self.cursor = self.previous(self.cursor),
                Key::Right => self.cursor = self.next(self.cursor),
                Key::Up => self.move_lines(-1),
                Key::Down => self.move_lines(1),
                Key::WordLeft => self.word_left(),
                Key::WordRight => self.word_right(),
                _ => {}
            }
            self.draw(console);
        }
    }
}
