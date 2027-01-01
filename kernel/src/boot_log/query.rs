//! Read-only queries over a caller-owned snapshot of a log ring.

/// Visit literal, case-sensitive matches without collecting line offsets.
/// Cancellation is checked on every line, including lines without a match.
pub fn visit_matches(
    text: &str, needle: &str, mut cancel: impl FnMut() -> bool,
    mut emit: impl FnMut(&str),
) -> Result<usize, ()> {
    let mut found = 0;
    for line in text.lines() {
        if cancel() { return Err(()); }
        if !needle.is_empty() && line.contains(needle) {
            emit(line);
            found += 1;
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selects_literal_lines_in_order_including_unicode_and_final_line() {
        let mut out = alloc::vec::Vec::new();
        let text = "[USB] ready\n[BLK] sdb: ошибка (IoError)\n[BLK] sdc: ready";
        assert_eq!(visit_matches(text, "[BLK]", || false, |line| out.push(alloc::string::String::from(line))), Ok(2));
        assert_eq!(out, ["[BLK] sdb: ошибка (IoError)", "[BLK] sdc: ready"]);
        assert_eq!(visit_matches(text, "[blk]", || false, |_| panic!()), Ok(0));
        assert_eq!(visit_matches(text, "", || false, |_| panic!()), Ok(0));
    }
    #[test]
    fn cancels_even_without_matching_lines() {
        let mut polls = 0;
        assert_eq!(visit_matches("one\ntwo\nthree", "[BLK]", || {
            polls += 1; polls == 2
        }, |_| panic!()), Err(()));
        assert_eq!(polls, 2);
        assert_eq!(visit_matches("", "x", || false, |_| panic!()), Ok(0));
    }
}
