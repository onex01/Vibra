#![allow(dead_code)]

extern crate alloc;

mod script {
    pub mod lexer {
        include!("../kernel/src/script/lexer.rs");
    }
    pub mod parser {
        include!("../kernel/src/script/parser.rs");
    }
}

use script::parser::Stmt;

#[test]
fn parses_for_loops_calls_and_nested_blocks() {
    let tokens = script::lexer::tokenize(
        "for i = 3 to 1 { if i > 1 { print abs(i); } } print len(\"ok\")",
    );
    let program = script::parser::parse(&tokens).unwrap();
    assert_eq!(program.len(), 2);
    assert!(matches!(program[0], Stmt::For { .. }));
    assert!(matches!(program[1], Stmt::Print(_)));
}

#[test]
fn rejects_unclosed_blocks_and_calls() {
    for source in ["while 1 { print 1", "print len(\"x\""] {
        let tokens = script::lexer::tokenize(source);
        assert!(script::parser::parse(&tokens).is_err(), "accepted: {source}");
    }
}

#[test]
fn recognizes_for_and_to_as_keywords() {
    assert_eq!(
        script::lexer::tokenize("for n = 1 to 2"),
        vec![
            script::lexer::Token::For,
            script::lexer::Token::Ident("n".into()),
            script::lexer::Token::Assign,
            script::lexer::Token::Number(1),
            script::lexer::Token::To,
            script::lexer::Token::Number(2),
            script::lexer::Token::Eof,
        ]
    );
}
