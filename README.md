# JAVELIN

**J**ava **A**ST **V**irtual-machine-free **E**ngine for **L**ightweight **I**ntellisense & **N**avigation

<p align="center">
  <strong>An independent, Rust-native, zero-JVM Java Language Server.</strong>
</p>

<p align="center">
  <a href="https://github.com/Aaditya945/JAVELIN">
    <img src="https://img.shields.io/badge/project-JAVELIN-blue?style=flat-square" alt="JAVELIN">
  </a>
  <a href="https://www.mozilla.org/MPL/2.0/">
    <img src="https://img.shields.io/badge/license-MPL--2.0-blue?style=flat-square" alt="MPL-2.0">
  </a>
  <img src="https://img.shields.io/badge/language-Rust-orange?style=flat-square" alt="Rust">
  <img src="https://img.shields.io/badge/runtime-Zero--JVM-success?style=flat-square" alt="Zero JVM"> 
</p>

JAVELIN is an independent Java Language Server built in Rust. It implements the **Language Server Protocol (LSP)** over standard input/output and provides Java editing intelligence without launching a Java Virtual Machine.

The project focuses on lightweight Java parsing, workspace-wide symbol intelligence, contextual code completion, bytecode inspection, and JDK indexing.

JAVELIN's server executable is named `kynora-java-lsp`, and its Rust library crate is named `kynora-java-engine`.

**Originally created by [Aaditya Singh Chauhan (@Aaditya945)](https://github.com/Aaditya945).**

---

## Table of Contents

- [Project Overview](#project-overview)
- [Current Development Status](#current-development-status)
- [Architecture](#architecture)
- [Core Capabilities](#core-capabilities)
- [JDK and Classpath Support](#jdk-and-classpath-support)
- [Compatibility and Limitations](#compatibility-and-limitations)
- [Building from Source](#building-from-source)
- [Running JAVELIN](#running-javelin)
- [IDE Integration](#ide-integration)
- [JDK Configuration](#jdk-configuration)
- [Development Roadmap](#development-roadmap)
- [Original Creator and Attribution](#original-creator-and-attribution)
- [License](#license)
- [Acknowledgements](#acknowledgements)

---

## Project Overview

Traditional Java language servers often rely on a JVM-based backend and can have a substantial runtime footprint.

JAVELIN explores a different approach: implement useful Java language-server functionality using a native Rust engine, while reading Java source and bytecode directly.

The server does not need to launch a JVM to operate.

### Design Goals

- **Zero-JVM runtime:** No Java Virtual Machine process is required to run the language server.
- **Low resource usage:** Keep the server's memory footprint and executable size small.
- **Native Java intelligence:** Parse Java source and inspect `.class`, `.jar`, JMOD, and JDK data.
- **Workspace awareness:** Understand project symbols across multiple source files.
- **Editor interoperability:** Use the standard Language Server Protocol rather than depending on a particular editor.
- **Correctness and determinism:** Handle document updates, indexing, imports, inheritance, and concurrent workspace changes carefully.

JAVELIN is an evolving language-server implementation. Its implemented feature set is described below; it should not be interpreted as complete feature parity with Eclipse JDT LS.

---

## Current Development Status

**Latest source milestone: M3.2.3**

The latest M3.2.3 commit records the following project results:

| Metric | Reported result |
|---|---:|
| Automated tests | 92 / 92 passing |
| Clippy with warnings denied | 0 warnings |
| Live RAM measurement | 8.28 MB |
| JVM required at runtime | No |

Memory usage depends on the operating system, editor, workspace, and JDK environment. The figures above are project-recorded measurements, not universal guarantees.

### Historical benchmark

The earlier M3.2.2 README recorded:

| Metric | M3.2.2 measurement |
|---|---:|
| Release executable | 4.93 MB |
| Private memory | 8.86 MB |
| Working set | 13.27 MB |
| Test suite | 71 / 71 passing |

The M3.2.2 measurements were taken in a live Cursor and JDK 21 setup. They are retained as historical benchmark data and should not be treated as fresh M3.2.3 measurements.

---

## Architecture

JAVELIN is organized around a Rust-based Java engine and an LSP-facing server.

```text
                    Editor / IDE
                         |
                         | Language Server Protocol
                         | JSON-RPC over stdio
                         |
                  kynora-java-lsp
                         |
                  Document Coordinator
                         |
             +-----------+-----------+
             |           |           |
          Parser      Documents    Diagnostics
             |           |           |
             +-----------+-----------+
                         |
                  Symbol Intelligence
                         |
             +-----------+-----------+
             |                       |
        Symbol Index            Classpath Index
             |                       |
       Workspace Source       JDK / JAR / CLASS
             |                       |
             +-----------+-----------+
                         |
               Contextual Completion
```

### Main Components

| Component | Responsibility |
|---|---|
| `parser.rs` | Java parsing using Tree-sitter |
| `documents.rs` | Document state and incremental edits |
| `line_index.rs` | LSP position and UTF-16/UTF-8 conversion |
| `coordinator.rs` | Per-document update coordination |
| `scope.rs` | Source-level symbols, scopes, imports, and type information |
| `index.rs` | Workspace-wide source symbol index |
| `classpath.rs` | Classpath, JAR indexing, inheritance, and external type lookup |
| `classfile.rs` | Pure-Rust JVM class-file and generic-signature parsing |
| `jdk.rs` | Modular JDK discovery and class indexing |
| `workspace.rs` | Workspace, source-file, JAR, and JDK indexing |
| `completion.rs` | Context-aware Java completion and chained type inference |
| `main.rs` | LSP server implementation and editor communication |

---

## Core Capabilities

### 1. Incremental Java Parsing

JAVELIN uses `tree-sitter-java` for Java source parsing.

- Incremental document updates.
- Document version validation.
- Atomic edit application and invalid-edit rejection.
- Syntax-error diagnostics.
- UTF-16 and UTF-8 position conversion.
- Consistent handling of document edits and editor buffers.

Diagnostics are currently syntax-oriented. They are not a substitute for full Java compiler diagnostics or semantic type checking.

### 2. Workspace Symbol Intelligence

JAVELIN maintains a project-wide symbol index.

Implemented functionality includes:

- Cross-file Go to Definition.
- Hover information for source symbols.
- Document Symbols.
- Workspace Symbol Search.
- Package and import resolution.
- Nested class name handling.
- Local variable and parameter scope resolution.
- Source-level Javadoc extraction.
- Workspace inheritance and member lookup.

The index is designed to keep open editor buffers and disk-backed files synchronized.

### 3. Context-Aware Code Completion

JAVELIN provides completion based on the expression and receiver at the current cursor position.

Implemented capabilities include:

- Instance member completion.
- Static member completion.
- Project-source completion.
- External JDK and JAR member completion.
- Inherited member lookup.
- Source-over-binary precedence.
- Import-aware type resolution.
- Private-member filtering for inherited members.
- Overload resolution.
- Varargs handling.
- Chained method return-type inference.
- Local and anonymous class completion contexts.
- Generic member information.

The completion engine also contains a comment-aware expression scanner that accounts for nested calls, quoted strings, Java text blocks, and other expression boundaries.

This is contextual completion intelligence, not a claim of complete Java language semantic analysis.

### 4. Java Generic Signature Parsing

JAVELIN includes a pure-Rust parser for JVM generic signature attributes.

Supported structures include:

- Class signatures.
- Field signatures.
- Method signatures.
- Type parameters and bounds.
- Multiple interface bounds.
- Wildcard type arguments.
- `? extends` and `? super`.
- Nested generic types.
- Generic information in hover and completion details.

Examples of generic types represented by the engine:

```java
ArrayList<E>
HashMap<K, V>
List<? extends Number>
List<? super Integer>
Outer<String>.Inner<Integer>
```

The parser enforces a bounded nesting depth to avoid unbounded recursive parsing.

### 5. Multi-File and Multi-Root Workspace Indexing

JAVELIN indexes Java source files across workspace folders.

- Multiple workspace roots.
- Workspace file creation, deletion, and renaming.
- Folder addition and removal.
- Bounded background indexing.
- Cancellation-aware indexing.
- Symlink-loop protection.
- URI normalization for Windows and POSIX paths.
- Per-document update coordination.
- Protection against stale asynchronous indexing results.

### 6. Java Class-File Parsing

JAVELIN reads JVM `.class` files directly in Rust.

It extracts information such as:

- Fully qualified class names.
- Fields and methods.
- Access modifiers.
- Static members.
- Method descriptors.
- Generic signature attributes.
- Inheritance information.
- Module export information.

The parser does not need to launch a JVM to inspect class files.

---

## JDK and Classpath Support

### JAR Indexing

JAVELIN can inspect `.jar` archives and index their class files without launching Java.

The implementation includes:

- Class-file extraction.
- Decompressed class-entry size limits.
- Duplicate-class handling.
- Classpath precedence.
- JAR replacement and removal handling.
- File-watcher integration.
- Per-JAR generation tracking.
- Workspace-folder ownership checks.

### Modular JDK Support

JAVELIN supports modular JDK 9+ installations through:

- `jmods/`
- `lib/modules` JIMAGE files

It includes:

- Lazy JDK class loading.
- A bounded 256-entry LRU cache.
- `module-info.class` export filtering.
- Filtering of non-exported packages.
- Support for uncompressed JIMAGE resources.
- Support for OpenJDK ZIP-compressed JIMAGE resources.

The engine can use fallback metadata for common JDK types when a full JDK installation is unavailable.

A real modular JDK is recommended for fuller standard-library intelligence.

---

## Compatibility and Limitations

JAVELIN is under active development. Its current boundaries should be understood before using it as a replacement for a mature Java language server.

| Area | Current status |
|---|---|
| Runtime | JVM not required |
| JDK layout | Modular JDK 9+ |
| Legacy JDK 8 `rt.jar` | Unsupported |
| JIMAGE ZIP compression | Supported |
| JIMAGE `compact-cp` compression | Unsupported |
| Multi-release JAR entries | Versioned entries are skipped; base entries are indexed |
| Java diagnostics | Syntax diagnostics, not full semantic compiler diagnostics |
| Maven/Gradle | Java-version detection, not full dependency/build resolution |
| Semantic refactoring | Not currently implemented |
| Auto-import | Not currently implemented |
| Signature help | Planned |
| Full `ct.sym` target-version API filtering | Planned |

The class-file parser also has a documented limitation around complete JVM Modified UTF-8 decoding for supplementary Unicode characters.

---

## Building from Source

### Requirements

- Rust toolchain with Cargo.
- Git.
- A modular JDK 9+ installation is optional but recommended for real JDK indexing and JDK integration testing.

The language server itself does not require Java to be launched at runtime.

### Clone the Repository

```bash
git clone https://github.com/Aaditya945/JAVELIN.git
cd JAVELIN
```

### Run Tests

```bash
cargo test --release --locked -- --test-threads=1
```

### Run Clippy

```bash
cargo clippy --all-targets --all-features --locked -- -D warnings
```

### Build the Release Binaries

```bash
cargo build --release --locked
```

The generated binaries are located at:

**Windows**

```text
target/release/kynora-java-lsp.exe
target/release/kynora-bench.exe
```

**Linux / macOS**

```text
target/release/kynora-java-lsp
target/release/kynora-bench
```

---

## Running JAVELIN

JAVELIN communicates over standard input and output using the Language Server Protocol.

You can start the server executable directly:

**Windows PowerShell**

```powershell
.\target\release\kynora-java-lsp.exe
```

**Linux / macOS**

```bash
./target/release/kynora-java-lsp
```

Normally, an editor or IDE launches the executable as a child process and manages the LSP communication automatically.

---

## IDE Integration

JAVELIN uses standard LSP communication over `stdio`. It is not tied to one editor.

### 1. VS Code / Cursor

For editors using `vscode-languageclient`:

```javascript
const { LanguageClient, TransportKind } = require("vscode-languageclient/node");

const serverOptions = {
  command: "/path/to/kynora-java-lsp",
  transport: TransportKind.stdio,
};

const clientOptions = {
  documentSelector: [
    { scheme: "file", language: "java" }
  ],

  initializationOptions: {
    // Optional: provide a specific JDK installation.
    jdkHome: "C:\\Program Files\\Java\\jdk-21"
  }
};

const client = new LanguageClient(
  "javelin",
  "JAVELIN Java LSP",
  serverOptions,
  clientOptions
);

client.start();
```

### 2. Neovim

A basic LSP launch configuration:

```lua
vim.api.nvim_create_autocmd("FileType", {
  pattern = "java",
  callback = function()
    vim.lsp.start({
      name = "javelin",
      cmd = { "/path/to/kynora-java-lsp" },
      root_dir = vim.fs.root(0, {
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        ".git"
      }),
    })
  end,
})
```

### 3. Custom Desktop IDEs

Custom IDEs built with technologies such as Tauri, Rust, Electron, or other desktop frameworks can launch JAVELIN as a background child process.

The editor should:

1. Start `kynora-java-lsp`.
2. Connect its standard input and output streams.
3. Exchange Content-Length-framed JSON-RPC messages.
4. Send the standard LSP initialization and document lifecycle notifications.
5. Issue completion, hover, definition, and symbol requests.

### 4. Zed and Other LSP-Compatible Editors

Editors that support custom language servers can integrate JAVELIN by launching the server executable over `stdio` and registering it for Java files.

Exact configuration depends on the editor's LSP configuration format.

---

## JDK Configuration

JAVELIN can automatically discover a modular JDK installation.

The implementation checks workspace Java-version configuration, environment variables, PATH, and common installation locations.

Supported workspace version sources include:

- `.java-version`
- Maven `pom.xml` compiler properties
- Gradle `build.gradle`
- Gradle Kotlin DSL `build.gradle.kts`
- `JAVA_HOME`
- Java executables discovered through `PATH`

### Explicit JDK Configuration

An IDE can optionally pass a JDK installation path through LSP `initializationOptions`:

```json
{
  "jdkHome": "C:\\Program Files\\Eclipse Adoptium\\jdk-21"
}
```

When supplied, the explicit JDK path takes precedence over automatic discovery.

---

## Development Roadmap

The roadmap below distinguishes completed milestones from planned work.

### Completed

- M1.3.1 – M3.1: Incremental core, source indexing, multi-file symbols, class-file parsing, and JAR indexing.
- M3.2.1: Modular JDK discovery, JMOD/JIMAGE indexing, module exports, and bounded LRU caching.
- M3.2.2: Generic JVM signature parsing, source generic information, generic hover, and completion details.
- M3.2.3: Chained method return-type inference, overload resolution, local and anonymous class contexts, and Java expression-scanner hardening.

### Planned

- Further generic type-argument substitution and inference improvements.
- JDK `src.zip` documentation support.
- Signature help.
- More complete per-project JDK and `ct.sym` API-version handling.
- Semantic diagnostics.
- Auto-import support.
- Maven and Gradle dependency integration.
- Safe rename and additional refactoring capabilities.
- Persistent disk indexing and cache support.

Roadmap items are targets, not promises of currently available functionality.

---

## Official Project Links

| Resource | Link |
|---|---|
| Official Repository | [Aaditya945/JAVELIN](https://github.com/Aaditya945/JAVELIN) |
| Original Creator | [Aaditya Singh Chauhan](https://github.com/Aaditya945) |
| GitHub Profile | [@Aaditya945](https://github.com/Aaditya945) |
| Issues and Bug Reports | [GitHub Issues](https://github.com/Aaditya945/JAVELIN/issues) |
| Source Code | [Repository Source](https://github.com/Aaditya945/JAVELIN/tree/main/src) |
| Releases | [GitHub Releases](https://github.com/Aaditya945/JAVELIN/releases) |
| License | [MPL-2.0](https://www.mozilla.org/MPL/2.0/) |

The GitHub repository is the canonical source for official JAVELIN development, source code, issue tracking, and releases.

---

## Original Creator and Attribution

**JAVELIN was originally conceived and created by Aaditya Singh Chauhan (Aaditya945).**

- Name: Aaditya Singh Chauhan
- GitHub: [@Aaditya945](https://github.com/Aaditya945)
- Official Repository: [Aaditya945/JAVELIN](https://github.com/Aaditya945/JAVELIN)

JAVELIN is an independent project. Its original project identity and development history are associated with its original creator.

Third-party forks and redistributions may use, modify, and redistribute the project according to the applicable license terms. They must not falsely claim to be the official JAVELIN repository or imply endorsement by its original creator.

See [NOTICE.md](NOTICE.md) for the project's attribution notice.

---

## License

JAVELIN is licensed under the **Mozilla Public License 2.0 (MPL-2.0)**.

See the [LICENSE](LICENSE) file for the complete license terms.

Official license text: https://www.mozilla.org/MPL/2.0/

Third-party libraries and dependencies remain subject to their respective licenses and copyright notices.

---

## Acknowledgements

Thank you to everyone who explores, tests, reports issues, and contributes to the development of JAVELIN.

JAVELIN is built using open-source Rust libraries and tools, including:

- [Tree-sitter](https://tree-sitter.github.io/tree-sitter/)
- [tree-sitter-java](https://github.com/tree-sitter/tree-sitter-java)
- [tower-lsp](https://github.com/ebkalderon/tower-lsp)
- [Tokio](https://tokio.rs/)
- [Serde](https://serde.rs/)

Please consult `Cargo.toml`, `Cargo.lock`, and the relevant upstream license files for dependency details.

---

<p align="center">
  <strong>JAVELIN</strong><br>
  Originally created by <a href="https://github.com/Aaditya945">Aaditya Singh Chauhan (@Aaditya945)</a><br>
  <a href="https://github.com/Aaditya945/JAVELIN">Official Repository</a>
</p>
