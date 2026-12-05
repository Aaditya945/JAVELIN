# JAVELIN

**J**ava **A**ST **V**irtual-machine-free **E**ngine for **L**ightweight **I**ntellisense & **N**avigation

JAVELIN (`kynora-java-lsp`) is a fast, zero-JVM, Rust-native Java Language Server built to replace heavyweight ~500 MB JVM-based language servers (such as Eclipse JDT.LS) with a single **~4.79 MB** standalone binary running in **~5 MB RAM**.

---

## Benchmarks & Verified Status (v0.3.2-alpha / M3.2.1)

| Metric | Result |
| :--- | :--- |
| **Release Binary Size** | **4.79 MB** (`kynora-java-lsp.exe`) |
| **Live Memory Footprint** | **~5.25 MB** working set |
| **JVM Required at Runtime** | **None (Zero-JVM)** |
| **Automated Test Suite** | **61 / 61 passing** (Debug & Release, `rustc 1.98.1`) |
| **Clippy (`-D warnings`)** | **0 warnings, 0 errors** |
| **Live IDE Verification** | Cursor + Eclipse Temurin JDK 21 + Gson JARs |

---

## Core Capabilities (M3.2.1)

- **Incremental Parsing & Diagnostics**: `tree-sitter-java` with monotonic document versioning, atomic invalid-edit rollback, and UTF-16/UTF-8 `LineIndex` alignment.
- **Multi-File Project Intelligence**: Cross-file Go-to-Definition, Hover (signature + Javadoc), Workspace Symbol Search (`workspace/symbol`), and Windows/POSIX URI normalization.
- **Zero-JVM Bytecode & JAR Indexing**: Pure-Rust `.class` parser and `.jar` indexer with 16 MB entry size caps, deterministic multi-release skipping, case-insensitive `.jar` watcher updates, and per-JAR generation tracking.
- **Real Modular JDK 9+ Support**: Zero-JVM discovery across `jmods/` and `lib/modules` (`jimage`, including 29-byte `0xCAFEFAFA` ZIP-compressed resources), `module-info.class` export filtering (`jdk.internal.*` hidden), and a bounded 256-entry LRU cache.
- **Smart Precedence & Inheritance**: Source-over-binary precedence, project-source inheritance with `private`/`static` visibility filtering, and chained external field completion.

---

## Building from Source

```powershell
cargo test --release --locked
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo build --release --locked
```

The standalone binary is produced at `target/release/kynora-java-lsp.exe` (Windows) or `target/release/kynora-java-lsp` (macOS/Linux).

---

## How to Integrate JAVELIN into IDEs

JAVELIN speaks the standard **Language Server Protocol (LSP) over `stdio` (`stdin`/`stdout`)**. Any editor or IDE can launch the binary directly as a background child process—no JVM flags or workspace `.metadata` directories required.

### Optional `initializationOptions`
You can optionally pass a specific JDK path during LSP `initialize` (otherwise JAVELIN auto-detects from `.java-version`, `pom.xml`, `build.gradle(.kts)`, `JAVA_HOME`, or `PATH`):

```json
{
  "jdkHome": "C:\\Program Files\\Eclipse Adoptium\\jdk-21.0.11.10-hotspot"
}
```

### 1. VS Code / Cursor Extension (`vscode-languageclient`)
```js
const { LanguageClient, TransportKind } = require("vscode-languageclient/node");

const serverOptions = {
  command: "/path/to/kynora-java-lsp.exe",
  transport: TransportKind.stdio,
};

const clientOptions = {
  documentSelector: [{ scheme: "file", language: "java" }],
  initializationOptions: {
    // Optional: override auto-detected JDK
    // jdkHome: "C:\\Program Files\\Java\\jdk-21"
  },
};

const client = new LanguageClient("javelin", "JAVELIN Java LSP", serverOptions, clientOptions);
client.start();
```

### 2. Custom Desktop IDEs (e.g., Tauri / Rust / Electron)
Spawn `kynora-java-lsp` with piped `stdin` and `stdout`, then exchange standard `Content-Length`-framed JSON-RPC 2.0 LSP messages (`initialize` -> `initialized` -> `textDocument/didOpen` -> `didChange` -> `completion` / `hover` / `definition`).

### 3. Neovim (`nvim-lspconfig`)
```lua
vim.api.nvim_create_autocmd("FileType", {
  pattern = "java",
  callback = function()
    vim.lsp.start({
      name = "javelin",
      cmd = { "/path/to/kynora-java-lsp" },
      root_dir = vim.fs.root(0, { "pom.xml", "build.gradle", "build.gradle.kts", ".git" }),
    })
  end,
})
```

### 4. Zed (`settings.json` / Custom LSP)
Configure a custom Java language server pointing to `kynora-java-lsp` over `stdio` for `.java` files.

---

## Roadmap
- **M1.3.1 – M3.1**: Incremental core, multi-file symbols, external `.jar` & `.class` parsing *(Complete)*
- **M3.2.1**: Real modular JDK (`jmods` / `jimage`) + `module-info` exports + bounded LRU *(Complete)*
- **M3.2.2 – M3.2.5**: Generic `Signature` attributes, chained method return-type inference, generic substitution, overloads & nested types *(Next)*
