# JAVELIN
**J**ava **A**ST **V**irtual-machine-free **E**ngine for **L**ightweight **I**ntellisense & **N**avigation

Fast, zero-JVM, Rust-native Java Language Server (`kynora-java-lsp`) delivering IDE intelligence in ~5 MB RAM instead of ~500 MB+ JVM servers.

## Highlights (v0.3.2-alpha / M3.2.1)
- ~4.79 MB standalone binary, ~5 MB live RAM, sub-20ms init
- Incremental `tree-sitter-java` parsing & diagnostics
- Cross-file Go-to-Definition, Hover, Workspace Symbols
- Zero-JVM `.class`, `.jar`, `.jmod` & `lib/modules` indexing with `module-info.class` export filtering and 256-entry LRU cache
- 61/61 tests passing (Debug & Release), 0 Clippy warnings
