//! Run with `bash .ci/run bash scripts/host-test.sh --test tty_state`.

extern crate alloc;

#[path = "../../../kernel/src/shell/tty_state.rs"]
mod tty_state;

use tty_state::{
    InputEvent, InputOutcome, InputSource, OutputSink, TtyEndpoint, TtyState, HISTORY_CAPACITY,
    MAX_LINE_BYTES,
};

fn type_text(tty: &mut TtyState, text: &str) {
    for ch in text.chars() {
        assert_eq!(
            tty.accept_input(tty.input_source(), InputEvent::Char(ch)),
            InputOutcome::Edited
        );
    }
}

#[test]
fn local_and_serial_sessions_keep_cwd_history_and_io_separate() {
    let mut local = TtyState::new(TtyEndpoint::Local);
    let mut serial = TtyState::new(TtyEndpoint::Serial);
    assert_eq!(local.input_source(), InputSource::Keyboard);
    assert_eq!(serial.input_source(), InputSource::Serial);
    assert_eq!(local.output_sink(), OutputSink::Framebuffer);
    assert_eq!(serial.output_sink(), OutputSink::Serial);
    assert_eq!(local.cwd(), "/");
    assert_eq!(serial.cwd(), "/");
    assert!(local.set_cwd("/mnt/local"));
    assert!(serial.set_cwd("/mnt/serial"));

    type_text(&mut local, "ls");
    type_text(&mut serial, "pwd");
    for event in [
        InputEvent::Char('x'),
        InputEvent::Backspace,
        InputEvent::Submit,
        InputEvent::Clear,
    ] {
        assert_eq!(
            local.accept_input(InputSource::Serial, event),
            InputOutcome::Ignored
        );
        assert_eq!(
            serial.accept_input(InputSource::Keyboard, event),
            InputOutcome::Ignored
        );
    }
    assert_eq!(
        serial.accept_input(InputSource::Serial, InputEvent::Submit),
        InputOutcome::Submitted("pwd".into())
    );
    assert_eq!(serial.line(), "");
    assert_eq!(local.line(), "ls");
    assert!(local.history().next().is_none());
    assert_eq!(
        local.accept_input(InputSource::Keyboard, InputEvent::Submit),
        InputOutcome::Submitted("ls".into())
    );
    assert_eq!(local.history().collect::<Vec<_>>(), ["ls"]);
    assert_eq!(serial.history().collect::<Vec<_>>(), ["pwd"]);
    assert_eq!(local.cwd(), "/mnt/local");
    assert_eq!(serial.cwd(), "/mnt/serial");
}

#[test]
fn invalid_cwd_preserves_the_previous_path() {
    let mut tty = TtyState::new(TtyEndpoint::Local);
    assert!(tty.set_cwd("/диск"));
    for path in ["", "relative/path", "/bad\0path"] {
        assert!(!tty.set_cwd(path));
        assert_eq!(tty.cwd(), "/диск");
    }
    assert!(tty.set_cwd("/"));
    assert_eq!(tty.cwd(), "/");
}

#[test]
fn history_evicts_oldest_and_preserves_the_submitted_text() {
    let mut tty = TtyState::new(TtyEndpoint::Serial);
    for n in 0..HISTORY_CAPACITY + 2 {
        let text = format!("  cmd {n}  ");
        type_text(&mut tty, &text);
        assert_eq!(
            tty.accept_input(InputSource::Serial, InputEvent::Submit),
            InputOutcome::Submitted(text)
        );
    }
    for text in ["", "   "] {
        type_text(&mut tty, text);
        assert_eq!(
            tty.accept_input(InputSource::Serial, InputEvent::Submit),
            InputOutcome::Submitted(text.into())
        );
    }
    type_text(&mut tty, "discarded draft");
    assert_eq!(
        tty.accept_input(InputSource::Serial, InputEvent::Clear),
        InputOutcome::Edited
    );
    assert_eq!(tty.line(), "");
    let expected: Vec<_> = (2..HISTORY_CAPACITY + 2)
        .map(|n| format!("  cmd {n}  "))
        .collect();
    assert!(tty.history().eq(expected.iter().map(String::as_str)));
    assert_eq!(
        tty.history().next_back(),
        expected.last().map(String::as_str)
    );
}

#[test]
fn input_limit_and_backspace_keep_utf8_intact() {
    let mut tty = TtyState::new(TtyEndpoint::Local);
    assert_eq!(
        tty.accept_input(InputSource::Keyboard, InputEvent::Backspace),
        InputOutcome::Ignored
    );
    for ch in ['\0', '\r', '\n', '\u{3}', '\u{1a}'] {
        assert_eq!(
            tty.accept_input(InputSource::Keyboard, InputEvent::Char(ch)),
            InputOutcome::Ignored
        );
    }
    let prefix = "a".repeat(MAX_LINE_BYTES - 2);
    type_text(&mut tty, &prefix);
    assert_eq!(
        tty.accept_input(InputSource::Keyboard, InputEvent::Char('🦀')),
        InputOutcome::LineFull
    );
    assert_eq!(tty.line(), prefix);
    type_text(&mut tty, "я");
    assert_eq!(tty.line().len(), MAX_LINE_BYTES);
    assert_eq!(
        tty.accept_input(InputSource::Keyboard, InputEvent::Char('b')),
        InputOutcome::LineFull
    );
    assert_eq!(
        tty.accept_input(InputSource::Keyboard, InputEvent::Backspace),
        InputOutcome::Edited
    );
    assert_eq!(tty.line(), prefix);
}
