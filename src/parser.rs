use std::cell::RefCell;
use tree_sitter::{Parser, Tree};

thread_local! {
    static THREAD_PARSER: RefCell<Parser> = RefCell::new({
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_java::LANGUAGE.into())
            .expect("Failed to load tree-sitter-java grammar");
        parser
    });
}

pub fn parse_java(source: &str, old_tree: Option<&Tree>) -> Option<Tree> {
    THREAD_PARSER.with(|cell| {
        let mut parser = cell.borrow_mut();
        parser.parse(source, old_tree)
    })
}
