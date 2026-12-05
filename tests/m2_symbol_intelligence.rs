use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tower_lsp::lsp_types::{HoverContents, Position, Url};

use kynora_java_engine::index::SymbolIndex;
use kynora_java_engine::line_index::LineIndex;
use kynora_java_engine::parser::parse_java;
use kynora_java_engine::scope::{build_file_symbol_model, goto_definition, hover_info};
use kynora_java_engine::vfs::{normalize_uri, FileSource, Vfs};
use kynora_java_engine::workspace::{
    deduplicate_roots, index_disk_file, index_workspace_roots, remove_disk_or_workspace_file,
    remove_workspace_folder_entries, spawn_workspace_indexing,
};

fn make_temp_workspace(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("kynora_m2_{tag}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn extracts_package_and_structured_imports() {
    let src = "\
package com.kynora.app;

import java.util.List;
import static java.lang.Math.PI;
import java.io.*;

public class Main {
    private List items;
}
";
    let tree = parse_java(src, None).unwrap();
    let idx = LineIndex::new(src);
    let model = build_file_symbol_model(&tree, src, &idx);
    assert_eq!(model.package.as_deref(), Some("com.kynora.app"));
    assert_eq!(model.import_specs.len(), 3);
    assert!(!model.import_specs[0].is_static && !model.import_specs[0].is_wildcard);
    assert!(model.import_specs[1].is_static && !model.import_specs[1].is_wildcard);
    assert!(!model.import_specs[2].is_static && model.import_specs[2].is_wildcard);
}

#[test]
fn nested_class_produces_hierarchical_fqn() {
    let src = "\
package com.example;

public class Outer {
    public class Inner {
        public void run() {}
    }
}
";
    let uri = Url::parse("file:///Outer.java").unwrap();
    let vfs = Vfs::new();
    let index = SymbolIndex::new();
    let id = vfs.set_open_buffer(&uri, Arc::from(src));
    let tree = parse_java(src, None).unwrap();
    let idx = LineIndex::new(src);
    let model = Arc::new(build_file_symbol_model(&tree, src, &idx));
    index.update_file(id, uri, model);

    assert_eq!(index.lookup_fqn("com.example.Outer").len(), 1);
    assert_eq!(index.lookup_fqn("com.example.Outer.Inner").len(), 1);
    assert_eq!(index.lookup_fqn("com.example.Outer.Inner.run").len(), 1);
}

#[test]
fn local_variable_not_visible_before_declaration() {
    let src = "\
public class ScopeOrder {
    public void test() {
        System.out.println(x);
        int x = 10;
        System.out.println(x);
    }
}
";
    let uri = Url::parse("file:///ScopeOrder.java").unwrap();
    let tree = parse_java(src, None).unwrap();
    let idx = LineIndex::new(src);
    let model = build_file_symbol_model(&tree, src, &idx);

    assert!(goto_definition(&uri, &tree, src, &idx, &model, Position::new(2, 27)).is_none());
    let after = goto_definition(&uri, &tree, src, &idx, &model, Position::new(4, 27)).unwrap();
    assert_eq!(after.range.start.line, 3);
}

#[test]
fn local_goto_definition_resolves_field_parameter_and_shadowed_local() {
    let src = "\
package com.kynora.demo;

public class Calculator {
    private int tax = 10;

    public int compute(int base) {
        int tax = 5;
        return base + tax;
    }

    public int getDefaultTax() {
        return tax;
    }
}
";
    let uri = Url::parse("file:///Calculator.java").unwrap();
    let tree = parse_java(src, None).unwrap();
    let idx = LineIndex::new(src);
    let model = build_file_symbol_model(&tree, src, &idx);

    assert_eq!(
        goto_definition(&uri, &tree, src, &idx, &model, Position::new(7, 23))
            .unwrap()
            .range
            .start
            .line,
        6
    );
    assert_eq!(
        goto_definition(&uri, &tree, src, &idx, &model, Position::new(7, 16))
            .unwrap()
            .range
            .start
            .line,
        5
    );
    assert_eq!(
        goto_definition(&uri, &tree, src, &idx, &model, Position::new(11, 16))
            .unwrap()
            .range
            .start
            .line,
        3
    );
}

#[test]
fn hover_returns_signature_kind_package_and_annotated_javadoc() {
    let src = "\
package com.kynora.demo;

public class User {
    /** User display name. */
    private String name;

    /** Returns the user's display name. */
    @Deprecated
    public String getName() {
        return name;
    }
}
";
    let tree = parse_java(src, None).unwrap();
    let idx = LineIndex::new(src);
    let model = build_file_symbol_model(&tree, src, &idx);

    let hover = hover_info(&tree, src, &idx, &model, Position::new(9, 16)).unwrap();
    match hover.contents {
        HoverContents::Markup(m) => {
            assert!(m.value.contains("String name"));
            assert!(m.value.contains("User display name."));
        }
        _ => panic!("expected markdown hover"),
    }

    let method_hover = hover_info(&tree, src, &idx, &model, Position::new(8, 20)).unwrap();
    match method_hover.contents {
        HoverContents::Markup(m) => {
            assert!(m.value.contains("String getName()"));
            assert!(m.value.contains("Returns the user's display name."));
        }
        _ => panic!("expected markdown hover"),
    }
}

#[test]
fn ambiguous_short_names_are_not_guessed_and_uri_normalizes() {
    let u1 = Url::parse("file:///C:/Demo/Main.java").unwrap();
    let u2 = Url::parse("file:///c:/Demo/Main.java").unwrap();
    assert_eq!(normalize_uri(&u1), normalize_uri(&u2));

    let vfs = Vfs::new();
    let index = SymbolIndex::new();

    for (path, pkg) in [
        ("file:///A/Dup.java", "pkg.a"),
        ("file:///B/Dup.java", "pkg.b"),
    ] {
        let u = Url::parse(path).unwrap();
        let src = format!("package {pkg};\npublic class Dup {{}}\n");
        let t = parse_java(&src, None).unwrap();
        let idx = LineIndex::new(&src);
        let m = Arc::new(build_file_symbol_model(&t, &src, &idx));
        let id = vfs.set_open_buffer(&u, Arc::from(src));
        index.update_file(id, u, m);
    }

    let caller_uri = Url::parse("file:///Caller.java").unwrap();
    let caller_src = "package app;\npublic class Caller { Dup d; }\n";
    let caller_t = parse_java(caller_src, None).unwrap();
    let caller_idx = LineIndex::new(caller_src);
    let caller_m = Arc::new(build_file_symbol_model(&caller_t, caller_src, &caller_idx));
    let caller_id = vfs.set_open_buffer(&caller_uri, Arc::from(caller_src));
    index.update_file(caller_id, caller_uri.clone(), Arc::clone(&caller_m));

    // `Dup` exists in two packages and is not imported -> must NOT guess!
    assert!(index
        .goto_definition(
            caller_id,
            &caller_uri,
            &caller_t,
            caller_src,
            &caller_idx,
            &caller_m,
            Position::new(1, 23),
        )
        .is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_indexing_cross_file_definition_delete_and_dedup_roots() {
    let root = make_temp_workspace("cross_file");
    let pkg_dir = root.join("src").join("com").join("example");
    fs::create_dir_all(&pkg_dir).unwrap();

    let user_path = pkg_dir.join("User.java");
    fs::write(
        &user_path,
        "package com.example;\n\n/** Represents a workspace user. */\npublic class User {\n    public String username;\n}\n",
    )
    .unwrap();

    let main_path = root.join("src").join("Main.java");
    let main_src = "package app;\nimport com.example.User;\n\npublic class Main {\n    private User current;\n}\n";
    fs::write(&main_path, main_src).unwrap();

    let ignored_dir = root.join("target");
    fs::create_dir_all(&ignored_dir).unwrap();
    fs::write(
        ignored_dir.join("Generated.java"),
        "public class Generated {}",
    )
    .unwrap();

    assert_eq!(deduplicate_roots(vec![root.clone(), root.clone()]).len(), 1);

    let vfs = Arc::new(Vfs::new());
    let index = Arc::new(SymbolIndex::new());
    let count =
        index_workspace_roots(vec![root.clone()], Arc::clone(&vfs), Arc::clone(&index)).await;
    assert_eq!(count, 2);
    assert_eq!(index.indexed_file_count(), 2);

    let main_uri = Url::from_file_path(&main_path).unwrap();
    let user_uri = Url::from_file_path(&user_path).unwrap();
    let main_id = vfs.file_id(&main_uri).unwrap();
    let main_tree = parse_java(main_src, None).unwrap();
    let main_idx = LineIndex::new(main_src);
    let main_model = index.get_file_model(main_id).unwrap();

    let def = index
        .goto_definition(
            main_id,
            &main_uri,
            &main_tree,
            main_src,
            &main_idx,
            &main_model,
            Position::new(4, 13),
        )
        .unwrap();
    assert_eq!(normalize_uri(&def.uri), normalize_uri(&user_uri));
    assert_eq!(def.range.start.line, 3);

    // Open buffer must not be overwritten by disk indexing or disk DELETE watcher event
    vfs.set_open_buffer(
        &user_uri,
        Arc::from("package com.example;\npublic class EditedUser {}"),
    );
    assert!(!index_disk_file(&user_path, &vfs, &index));
    remove_disk_or_workspace_file(&user_uri, &vfs, &index);
    assert!(vfs.is_open(&user_uri));
    assert_eq!(
        vfs.get_entry(vfs.file_id(&user_uri).unwrap())
            .unwrap()
            .source,
        FileSource::OpenBuffer
    );

    // Removing workspace folder cleans up disk files but preserves open buffers
    let root_uri = Url::from_directory_path(&root).unwrap();
    remove_workspace_folder_entries(&root_uri, &vfs, &index);
    assert!(index.search_workspace_symbols("Main").is_empty());
    assert!(vfs.is_open(&user_uri));

    let _ = fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bounded_workspace_indexing_and_cancellation_work_cleanly() {
    let root = make_temp_workspace("large_ws");
    for i in 0..60 {
        let p = root.join(format!("Service{i}.java"));
        fs::write(
            p,
            format!("package com.kynora.bulk;\npublic class Service{i} {{ public int run{i}() {{ return {i}; }} }}\n"),
        )
        .unwrap();
    }

    let vfs = Arc::new(Vfs::new());
    let index = Arc::new(SymbolIndex::new());
    let indexed =
        index_workspace_roots(vec![root.clone()], Arc::clone(&vfs), Arc::clone(&index)).await;
    assert_eq!(indexed, 60);
    assert_eq!(index.indexed_file_count(), 60);

    // Cancellation must terminate promptly without hanging
    let handle = spawn_workspace_indexing(vec![root.clone()], vfs, index, Some(2));
    tokio::time::timeout(Duration::from_secs(2), handle.cancel_and_wait())
        .await
        .expect("workspace indexing cancellation timed out");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn priority_1_to_3_regressions_records_enums_lambdas_try_resources_and_imports() {
    use kynora_java_engine::workspace::handle_file_rename;

    // 1. Record components, enum constants, lambda parameters, try-with-resources
    let src = "\
package com.demo;
import java.io.Closeable;

public class Constructs {
    public enum Color { RED, GREEN }
    public record Point(int px, int py) {}

    public int run(java.util.List<Integer> list) {
        try (Closeable res = null) {
            list.forEach(item -> item.toString());
            return res.hashCode();
        }
    }
}
";
    let uri = Url::parse("file:///Constructs.java").unwrap();
    let vfs = Vfs::new();
    let index = SymbolIndex::new();
    let id = vfs.set_open_buffer(&uri, Arc::from(src));
    let tree = parse_java(src, None).unwrap();
    let idx = LineIndex::new(src);
    let model = Arc::new(build_file_symbol_model(&tree, src, &idx));
    index.update_file(id, uri.clone(), Arc::clone(&model));

    assert_eq!(index.lookup_fqn("com.demo.Constructs.Color.RED").len(), 1);
    assert_eq!(index.lookup_fqn("com.demo.Constructs.Point.px").len(), 1);

    // Lambda parameter `item` (line 9, col 33) resolves to `item` parameter (line 9, col 25)
    let lambda_def = goto_definition(&uri, &tree, src, &idx, &model, Position::new(9, 34)).unwrap();
    assert_eq!(lambda_def.range.start.line, 9);

    // Try-with-resources `res` (line 10, col 19) resolves to `res` declaration (line 8)
    let res_def = goto_definition(&uri, &tree, src, &idx, &model, Position::new(10, 19)).unwrap();
    assert_eq!(res_def.range.start.line, 8);

    // 2. Prefix boundary: `/tmp/app` removal must NOT touch `/tmp/app2`
    let root1 = make_temp_workspace("app");
    let root2 = make_temp_workspace("app2");
    let f1 = root1.join("A.java");
    let f2 = root2.join("B.java");
    fs::write(&f1, "public class A {}").unwrap();
    fs::write(&f2, "public class B {}").unwrap();
    let u1 = Url::from_file_path(&f1).unwrap();
    let u2 = Url::from_file_path(&f2).unwrap();
    assert!(index_disk_file(&f1, &vfs, &index));
    assert!(index_disk_file(&f2, &vfs, &index));

    let dir1_uri = Url::from_directory_path(&root1).unwrap();
    remove_workspace_folder_entries(&dir1_uri, &vfs, &index);
    assert!(vfs.file_id(&u1).is_none());
    assert!(vfs.file_id(&u2).is_some());

    // 3. Rename lifecycle cleans old URI and indexes new URI
    let f2_renamed = root2.join("B2.java");
    fs::rename(&f2, &f2_renamed).unwrap();
    let u2_new = Url::from_file_path(&f2_renamed).unwrap();
    handle_file_rename(&u2, &u2_new, &vfs, &index);
    assert!(vfs.file_id(&u2).is_none());
    assert!(vfs.file_id(&u2_new).is_some());

    // 4. Static vs ordinary import distinction:
    // Non-static `import com.math.Util.add;` must NOT resolve method `add`;
    // static `import static com.math.Util.add;` MUST resolve method `add`.
    let util_uri = Url::parse("file:///Util.java").unwrap();
    let util_src = "package com.math;\npublic class Util { public static int add(int a, int b) { return a + b; } }\n";
    let util_t = parse_java(util_src, None).unwrap();
    let util_idx = LineIndex::new(util_src);
    let util_m = Arc::new(build_file_symbol_model(&util_t, util_src, &util_idx));
    let util_id = vfs.set_open_buffer(&util_uri, Arc::from(util_src));
    index.update_file(util_id, util_uri.clone(), util_m);

    let bad_caller_uri = Url::parse("file:///BadCaller.java").unwrap();
    let bad_src =
        "package app;\nimport com.math.Util.add;\npublic class BadCaller { int x = add(1, 2); }\n";
    let bad_t = parse_java(bad_src, None).unwrap();
    let bad_idx = LineIndex::new(bad_src);
    let bad_m = Arc::new(build_file_symbol_model(&bad_t, bad_src, &bad_idx));
    let bad_id = vfs.set_open_buffer(&bad_caller_uri, Arc::from(bad_src));
    index.update_file(bad_id, bad_caller_uri.clone(), Arc::clone(&bad_m));
    assert!(index
        .goto_definition(
            bad_id,
            &bad_caller_uri,
            &bad_t,
            bad_src,
            &bad_idx,
            &bad_m,
            Position::new(2, 34),
        )
        .is_none());

    let good_caller_uri = Url::parse("file:///GoodCaller.java").unwrap();
    let good_src = "package app;\nimport static com.math.Util.add;\npublic class GoodCaller { int x = add(1, 2); }\n";
    let good_t = parse_java(good_src, None).unwrap();
    let good_idx = LineIndex::new(good_src);
    let good_m = Arc::new(build_file_symbol_model(&good_t, good_src, &good_idx));
    let good_id = vfs.set_open_buffer(&good_caller_uri, Arc::from(good_src));
    index.update_file(good_id, good_caller_uri.clone(), Arc::clone(&good_m));
    let resolved = index
        .goto_definition(
            good_id,
            &good_caller_uri,
            &good_t,
            good_src,
            &good_idx,
            &good_m,
            Position::new(2, 35),
        )
        .unwrap();
    assert_eq!(resolved.uri, util_uri);

    let _ = fs::remove_dir_all(&root1);
    let _ = fs::remove_dir_all(&root2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn final_m2_gap_tests_try_scope_compact_ctor_percent3a_stress_and_disk_snapshot() {
    use kynora_java_engine::coordinator::DocumentCoordinator;
    use std::thread;

    // 1. Windows `%3A` URI normalization
    let pct_uri = Url::parse("file:///C%3A/Demo/Main.java").unwrap();
    let plain_uri = Url::parse("file:///c:/Demo/Main.java").unwrap();
    assert_eq!(normalize_uri(&pct_uri), normalize_uri(&plain_uri));

    // 2. Try-with-resources scope does NOT leak into catch/finally + compact constructor extracted
    let src = "\
package com.demo;
import java.io.Closeable;

public class TryAndRecord {
    public record Box(int val) {
        public Box {
            if (val < 0) throw new IllegalArgumentException();
        }
    }

    public void work() {
        try (Closeable res = null) {
            res.close();
        } catch (Exception e) {
            res.toString();
        } finally {
            res.hashCode();
        }
    }
}
";
    let uri = Url::parse("file:///TryAndRecord.java").unwrap();
    let tree = parse_java(src, None).unwrap();
    let idx = LineIndex::new(src);
    let model = build_file_symbol_model(&tree, src, &idx);

    assert!(model.symbols.iter().any(|s| s.name == "Box"
        && matches!(
            s.kind,
            kynora_java_engine::scope::SymbolDefKind::Constructor
        )));

    // Inside try block (line 12): `res` resolves to line 11
    let in_try = goto_definition(&uri, &tree, src, &idx, &model, Position::new(12, 13)).unwrap();
    assert_eq!(in_try.range.start.line, 11);

    // Inside catch block (line 14) and finally block (line 16): `res` MUST NOT resolve
    assert!(goto_definition(&uri, &tree, src, &idx, &model, Position::new(14, 13)).is_none());
    assert!(goto_definition(&uri, &tree, src, &idx, &model, Position::new(16, 13)).is_none());

    // 3. `get_open_or_disk_snapshot` reads unopened disk file and prioritizes open buffer
    let root = make_temp_workspace("disk_snap");
    let f = root.join("DiskOnly.java");
    fs::write(&f, "public class DiskOnly { int fromDisk = 1; }").unwrap();
    let f_uri = Url::from_file_path(&f).unwrap();

    let coord = Arc::new(DocumentCoordinator::new(None, None));
    let disk_snap = coord.get_open_or_disk_snapshot(&f_uri).await.unwrap();
    assert!(disk_snap.text.contains("fromDisk"));
    assert_eq!(disk_snap.symbol_model.symbols[0].name, "DiskOnly");

    coord
        .open(
            f_uri.clone(),
            1,
            "public class DiskOnly { int fromEditor = 2; }".to_string(),
        )
        .await;
    let open_snap = coord.get_open_or_disk_snapshot(&f_uri).await.unwrap();
    assert!(open_snap.text.contains("fromEditor"));

    // Rename active open buffer migrates snapshot cleanly
    let f_new = root.join("RenamedOpen.java");
    let f_new_uri = Url::from_file_path(&f_new).unwrap();
    assert!(coord.rename_if_open(&f_uri, &f_new_uri).await);
    assert!(coord.get_latest_snapshot(&f_uri).await.is_none());
    assert!(coord
        .get_latest_snapshot(&f_new_uri)
        .await
        .unwrap()
        .text
        .contains("fromEditor"));

    coord.shutdown().await;

    // 4. Close-vs-disk-indexing race + concurrent SymbolIndex stress test
    let stress_vfs = Arc::new(Vfs::new());
    let stress_index = Arc::new(SymbolIndex::new());
    let mut handles = Vec::new();
    for t in 0..4 {
        let v = Arc::clone(&stress_vfs);
        let i = Arc::clone(&stress_index);
        handles.push(thread::spawn(move || {
            for step in 0..50 {
                let u = Url::parse(&format!("file:///Stress{}.java", step % 8)).unwrap();
                let s = format!(
                    "package p{t};\npublic class Stress{} {{ int f{step} = {step}; }}\n",
                    step % 8
                );
                let tr = parse_java(&s, None).unwrap();
                let li = LineIndex::new(&s);
                let m = Arc::new(build_file_symbol_model(&tr, &s, &li));
                let _ = i.commit_disk_if_not_open(&v, &u, Arc::from(s), m);
                let _ = i.search_workspace_symbols("Stress");
                if step % 5 == 0 {
                    let _ = i.remove_disk_if_not_open(&v, &u);
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn vfs_concurrent_open_vs_disk_removal_and_ast_comments() {
    use kynora_java_engine::symbols::extract_document_symbols;
    use std::thread;
    use tower_lsp::lsp_types::SymbolKind;

    // 1. AST package/import extraction ignores inline comments & preserves `import static` signature
    let src = "\
package /* c1 */ com.example.ast;
import /* c2 */ static java.lang.Math.PI;
public record Box(int v) {
    public Box {}
}
";
    let tree = parse_java(src, None).unwrap();
    let idx = LineIndex::new(src);
    let model = build_file_symbol_model(&tree, src, &idx);
    assert_eq!(model.package.as_deref(), Some("com.example.ast"));
    assert_eq!(model.import_specs[0].path, "java.lang.Math.PI");
    assert!(model.import_specs[0].is_static);
    assert!(model
        .symbols
        .iter()
        .any(|s| s.signature == "import static java.lang.Math.PI"));

    // Compact constructor appears in LSP documentSymbol outline
    let doc_syms = extract_document_symbols(&tree, src, &idx);
    let box_children = doc_syms[1].children.as_ref().unwrap();
    assert!(box_children
        .iter()
        .any(|c| c.name == "Box" && c.kind == SymbolKind::CONSTRUCTOR));

    // 2. VFS concurrent open-buffer vs disk-removal race: active OpenBuffer is never wiped
    let vfs = Arc::new(Vfs::new());
    let protected_uri = Url::parse("file:///ProtectedOpen.java").unwrap();
    vfs.set_open_buffer(&protected_uri, Arc::from("public class ProtectedOpen {}"));

    let mut handles = Vec::new();
    for t in 0..4 {
        let v = Arc::clone(&vfs);
        let p_uri = protected_uri.clone();
        handles.push(thread::spawn(move || {
            for i in 0..100 {
                // Must NEVER remove an active OpenBuffer
                assert!(v.remove_disk_file(&p_uri).is_none());
                assert!(v.is_open(&p_uri));

                let disk_uri = Url::parse(&format!("file:///TempDisk_{t}_{i}.java")).unwrap();
                let _ = v.set_disk_if_not_open(&disk_uri, Arc::from("class T {}"));
                let _ = v.remove_disk_file(&disk_uri);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert!(vfs.is_open(&protected_uri));
}

#[test]
fn ast_qualified_name_ignores_comments_across_all_import_kinds() {
    let src = "\
package /* c1 */ com /* c2 */ .example.ast;
import /* c3 */ com.foo /* c4 */ .Bar;
import /* c5 */ static java.lang.Math.PI;
import /* c6 */ java.util.*;
public class AstTest {}
";
    let tree = parse_java(src, None).unwrap();
    let idx = LineIndex::new(src);
    let model = build_file_symbol_model(&tree, src, &idx);

    assert_eq!(model.package.as_deref(), Some("com.example.ast"));
    assert_eq!(model.import_specs.len(), 3);
    assert_eq!(model.import_specs[0].path, "com.foo.Bar");
    assert!(!model.import_specs[0].is_static && !model.import_specs[0].is_wildcard);
    assert_eq!(model.import_specs[1].path, "java.lang.Math.PI");
    assert!(model.import_specs[1].is_static && !model.import_specs[1].is_wildcard);
    assert_eq!(model.import_specs[2].path, "java.util.*");
    assert!(!model.import_specs[2].is_static && model.import_specs[2].is_wildcard);
}

#[test]
fn wildcard_import_resolution_and_ambiguity_guard() {
    let vfs = Vfs::new();
    let index = SymbolIndex::new();

    // 1. Unique wildcard import (`import com.models.*;`) resolves `Account` cross-file
    let acct_uri = Url::parse("file:///Account.java").unwrap();
    let acct_src = "package com.models;\n/** Account entity. */\npublic class Account {}\n";
    let acct_t = parse_java(acct_src, None).unwrap();
    let acct_idx = LineIndex::new(acct_src);
    let acct_m = Arc::new(build_file_symbol_model(&acct_t, acct_src, &acct_idx));
    let acct_id = vfs.set_open_buffer(&acct_uri, Arc::from(acct_src));
    index.update_file(acct_id, acct_uri.clone(), acct_m);

    let caller_uri = Url::parse("file:///Service.java").unwrap();
    let caller_src =
        "package com.app;\nimport com.models.*;\npublic class Service { Account a; }\n";
    let caller_t = parse_java(caller_src, None).unwrap();
    let caller_idx = LineIndex::new(caller_src);
    let caller_m = Arc::new(build_file_symbol_model(&caller_t, caller_src, &caller_idx));
    let caller_id = vfs.set_open_buffer(&caller_uri, Arc::from(caller_src));
    index.update_file(caller_id, caller_uri.clone(), Arc::clone(&caller_m));

    let resolved = index
        .goto_definition(
            caller_id,
            &caller_uri,
            &caller_t,
            caller_src,
            &caller_idx,
            &caller_m,
            Position::new(2, 24),
        )
        .unwrap();
    assert_eq!(resolved.uri, acct_uri);
    assert_eq!(resolved.range.start.line, 2);

    // 2. Ambiguous wildcard imports (`import pkg.one.*; import pkg.two.*;`) with `Item` in both must NOT guess
    for (u_str, pkg) in [
        ("file:///OneItem.java", "pkg.one"),
        ("file:///TwoItem.java", "pkg.two"),
    ] {
        let u = Url::parse(u_str).unwrap();
        let s = format!("package {pkg};\npublic class Item {{}}\n");
        let t = parse_java(&s, None).unwrap();
        let i = LineIndex::new(&s);
        let m = Arc::new(build_file_symbol_model(&t, &s, &i));
        let id = vfs.set_open_buffer(&u, Arc::from(s));
        index.update_file(id, u, m);
    }

    let ambig_uri = Url::parse("file:///AmbigCaller.java").unwrap();
    let ambig_src = "package com.app;\nimport pkg.one.*;\nimport pkg.two.*;\npublic class AmbigCaller { Item x; }\n";
    let ambig_t = parse_java(ambig_src, None).unwrap();
    let ambig_idx = LineIndex::new(ambig_src);
    let ambig_m = Arc::new(build_file_symbol_model(&ambig_t, ambig_src, &ambig_idx));
    let ambig_id = vfs.set_open_buffer(&ambig_uri, Arc::from(ambig_src));
    index.update_file(ambig_id, ambig_uri.clone(), Arc::clone(&ambig_m));

    assert!(index
        .goto_definition(
            ambig_id,
            &ambig_uri,
            &ambig_t,
            ambig_src,
            &ambig_idx,
            &ambig_m,
            Position::new(3, 28),
        )
        .is_none());
}

#[test]
fn wildcard_disambiguates_duplicate_names_and_static_wildcard_works() {
    let vfs = Vfs::new();
    let index = SymbolIndex::new();

    // 1. `Account` exists in TWO packages -> workspace fallback CANNOT guess it.
    // Only `import com.models.*;` can disambiguate to `com.models.Account`.
    let acct_models_uri = Url::parse("file:///ModelsAccount.java").unwrap();
    let acct_models_src = "package com.models;\npublic class Account {}\n";
    let t1 = parse_java(acct_models_src, None).unwrap();
    let i1 = LineIndex::new(acct_models_src);
    let m1 = Arc::new(build_file_symbol_model(&t1, acct_models_src, &i1));
    let id1 = vfs.set_open_buffer(&acct_models_uri, Arc::from(acct_models_src));
    index.update_file(id1, acct_models_uri.clone(), m1);

    let acct_other_uri = Url::parse("file:///OtherAccount.java").unwrap();
    let acct_other_src = "package com.other;\npublic class Account {}\n";
    let t2 = parse_java(acct_other_src, None).unwrap();
    let i2 = LineIndex::new(acct_other_src);
    let m2 = Arc::new(build_file_symbol_model(&t2, acct_other_src, &i2));
    let id2 = vfs.set_open_buffer(&acct_other_uri, Arc::from(acct_other_src));
    index.update_file(id2, acct_other_uri, m2);

    let caller_uri = Url::parse("file:///WildcardCaller.java").unwrap();
    let caller_src =
        "package com.app;\nimport com.models.*;\npublic class WildcardCaller { Account a; }\n";
    let tc = parse_java(caller_src, None).unwrap();
    let ic = LineIndex::new(caller_src);
    let mc = Arc::new(build_file_symbol_model(&tc, caller_src, &ic));
    let idc = vfs.set_open_buffer(&caller_uri, Arc::from(caller_src));
    index.update_file(idc, caller_uri.clone(), Arc::clone(&mc));

    let resolved = index
        .goto_definition(
            idc,
            &caller_uri,
            &tc,
            caller_src,
            &ic,
            &mc,
            Position::new(2, 32),
        )
        .unwrap();
    assert_eq!(resolved.uri, acct_models_uri);

    // 2. Dedicated `import static pkg.Engine.*;` test with duplicate `boot()` in another class
    let engine_uri = Url::parse("file:///Engine.java").unwrap();
    let engine_src = "package pkg;\npublic class Engine { public static void boot() {} }\n";
    let te = parse_java(engine_src, None).unwrap();
    let ie = LineIndex::new(engine_src);
    let me = Arc::new(build_file_symbol_model(&te, engine_src, &ie));
    let ide = vfs.set_open_buffer(&engine_uri, Arc::from(engine_src));
    index.update_file(ide, engine_uri.clone(), me);

    let other_uri = Url::parse("file:///Other.java").unwrap();
    let other_src = "package pkg;\npublic class Other { public static void boot() {} }\n";
    let to = parse_java(other_src, None).unwrap();
    let io = LineIndex::new(other_src);
    let mo = Arc::new(build_file_symbol_model(&to, other_src, &io));
    let ido = vfs.set_open_buffer(&other_uri, Arc::from(other_src));
    index.update_file(ido, other_uri, mo);

    let static_caller_uri = Url::parse("file:///StaticCaller.java").unwrap();
    let static_caller_src = "package app;\nimport static pkg.Engine.*;\npublic class StaticCaller { void run() { boot(); } }\n";
    let tsc = parse_java(static_caller_src, None).unwrap();
    let isc = LineIndex::new(static_caller_src);
    let msc = Arc::new(build_file_symbol_model(&tsc, static_caller_src, &isc));
    let idsc = vfs.set_open_buffer(&static_caller_uri, Arc::from(static_caller_src));
    index.update_file(idsc, static_caller_uri.clone(), Arc::clone(&msc));

    let static_res = index
        .goto_definition(
            idsc,
            &static_caller_uri,
            &tsc,
            static_caller_src,
            &isc,
            &msc,
            Position::new(2, 43),
        )
        .unwrap();
    assert_eq!(static_res.uri, engine_uri);
    assert_eq!(static_res.range.start.line, 1);
}
