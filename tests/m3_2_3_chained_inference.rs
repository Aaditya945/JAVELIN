use std::path::PathBuf;
use std::sync::Arc;

use tower_lsp::lsp_types::{Position, Url};

use kynora_java_engine::classfile::{ClassMethodInfo, ParsedClassFile};
use kynora_java_engine::classpath::ClasspathIndex;
use kynora_java_engine::completion::context_completions;
use kynora_java_engine::index::SymbolIndex;
use kynora_java_engine::jdk::{discover_jdk, JdkConfig, JdkIndex};
use kynora_java_engine::line_index::LineIndex;
use kynora_java_engine::parser::parse_java;
use kynora_java_engine::scope::build_file_symbol_model;
use kynora_java_engine::vfs::Vfs;

fn pos_after_marker(src: &str, marker: &str) -> Position {
    let idx = src.find(marker).expect("marker in source") + marker.len();
    let before = &src[..idx];
    let line = before.bytes().filter(|&b| b == b'\n').count() as u32;
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col = before[line_start..].encode_utf16().count() as u32;
    Position::new(line, col)
}

fn labels_at_pos(
    src: &str,
    pos: Position,
    sym_idx: &SymbolIndex,
    cp: &ClasspathIndex,
) -> Vec<String> {
    let tree = parse_java(src, None).expect("parse_java");
    let li = LineIndex::new(src);
    let model = build_file_symbol_model(&tree, src, &li);
    context_completions(Some(&tree), src, &li, &model, sym_idx, cp, pos)
        .into_iter()
        .map(|i| i.label)
        .collect()
}

fn labels_after(
    src: &str,
    marker: &str,
    sym_idx: &SymbolIndex,
    cp: &ClasspathIndex,
) -> Vec<String> {
    labels_at_pos(src, pos_after_marker(src, marker), sym_idx, cp)
}

fn add_file(vfs: &Vfs, sym_idx: &SymbolIndex, uri: &str, src: &str) {
    let url = Url::parse(uri).unwrap();
    let tree = parse_java(src, None).unwrap();
    let li = LineIndex::new(src);
    let model = Arc::new(build_file_symbol_model(&tree, src, &li));
    let fid = vfs.set_open_buffer(&url, Arc::from(src));
    sym_idx.update_file(fid, url, model);
}

#[test]
fn chained_jdk_instance_and_static_methods_infer_return_types() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();

    let src1 = "public class Demo { void f(String s) { s.trim().toLowerCase(). } }";
    let labels1 = labels_after(src1, "s.trim().toLowerCase().", &sym_idx, &cp);
    assert!(labels1.iter().any(|l| l == "length"), "{labels1:?}");
    assert!(labels1.iter().any(|l| l == "substring"), "{labels1:?}");

    let src2 = "public class Demo { void f() { String.valueOf(42).trim(). } }";
    let labels2 = labels_after(src2, "String.valueOf(42).trim().", &sym_idx, &cp);
    assert!(labels2.iter().any(|l| l == "toUpperCase"), "{labels2:?}");
    assert!(labels2.iter().any(|l| l == "charAt"), "{labels2:?}");
}

#[test]
fn overload_resolution_arity_literals_nested_calls_varargs_and_ambiguity() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    let helper_src = concat!(
        "public class Example {\n",
        "    public String get() { return \"\"; }\n",
        "    public Integer get(int id) { return 1; }\n",
        "    public String get(String name) { return name; }\n",
        "    public Boolean get(boolean flag) { return flag; }\n",
        "    public java.io.PrintStream get(int a, String b) { return null; }\n",
        "    public String varTest(String first) { return first; }\n",
        "    public java.io.PrintStream varTest(String... many) { return null; }\n",
        "    public String ambigSame(Object o) { return \"\"; }\n",
        "    public String ambigSame(CharSequence c) { return \"\"; }\n",
        "    public String ambigDiff(Object o) { return \"\"; }\n",
        "    public Integer ambigDiff(CharSequence c) { return 1; }\n",
        "    public static String of(int x) { return \"\"; }\n",
        "    public static java.io.PrintStream of(String s) { return null; }\n",
        "}\n",
    );
    add_file(&vfs, &sym_idx, "file:///Example.java", helper_src);

    // 1. Arity 0 -> String
    let s0 = "public class C { void f(Example ex) { ex.get(). } }";
    let l0 = labels_after(s0, "ex.get().", &sym_idx, &cp);
    assert!(l0.iter().any(|l| l == "toUpperCase"), "{l0:?}");

    // 2. Integer literal -> Integer (not String!)
    let s_int = "public class C { void f(Example ex) { ex.get(10). } }";
    let l_int = labels_after(s_int, "ex.get(10).", &sym_idx, &cp);
    assert!(!l_int.iter().any(|l| l == "toUpperCase"), "{l_int:?}");

    // 3. String literal -> String
    let s_str = "public class C { void f(Example ex) { ex.get(\"hello\"). } }";
    let l_str = labels_after(s_str, "ex.get(\"hello\").", &sym_idx, &cp);
    assert!(l_str.iter().any(|l| l == "toUpperCase"), "{l_str:?}");

    // 4. Boolean literal -> Boolean (not String!)
    let s_bool = "public class C { void f(Example ex) { ex.get(true). } }";
    let l_bool = labels_after(s_bool, "ex.get(true).", &sym_idx, &cp);
    assert!(!l_bool.iter().any(|l| l == "toUpperCase"), "{l_bool:?}");

    // 5. Multi-argument (int, String) -> PrintStream
    let s_multi = "public class C { void f(Example ex) { ex.get(1, \"x\"). } }";
    let l_multi = labels_after(s_multi, "ex.get(1, \"x\").", &sym_idx, &cp);
    assert!(l_multi.iter().any(|l| l == "println"), "{l_multi:?}");

    // 6. Nested method call argument: `ex.get(s.trim()).` -> String overload
    let s_nested = "public class C { void f(Example ex, String s) { ex.get(s.trim()). } }";
    let l_nested = labels_after(s_nested, "ex.get(s.trim()).", &sym_idx, &cp);
    assert!(l_nested.iter().any(|l| l == "toUpperCase"), "{l_nested:?}");

    // 7. Fixed-arity preferred over varargs for 1 arg (`varTest("a")` -> String), varargs for 2 args (`varTest("a", "b")` -> PrintStream)
    let s_va1 = "public class C { void f(Example ex) { ex.varTest(\"a\"). } }";
    let l_va1 = labels_after(s_va1, "ex.varTest(\"a\").", &sym_idx, &cp);
    assert!(l_va1.iter().any(|l| l == "toUpperCase"), "{l_va1:?}");

    let s_va2 = "public class C { void f(Example ex) { ex.varTest(\"a\", \"b\"). } }";
    let l_va2 = labels_after(s_va2, "ex.varTest(\"a\", \"b\").", &sym_idx, &cp);
    assert!(l_va2.iter().any(|l| l == "println"), "{l_va2:?}");

    // 8. Ambiguous null with SAME return type -> safe to return String
    let s_amb_same = "public class C { void f(Example ex) { ex.ambigSame(null). } }";
    let l_amb_same = labels_after(s_amb_same, "ex.ambigSame(null).", &sym_idx, &cp);
    assert!(l_amb_same.iter().any(|l| l == "toUpperCase"), "{l_amb_same:?}");

    // 9. Ambiguous null with DIFFERENT return types -> MUST suppress unsafe inference
    let s_amb_diff = "public class C { void f(Example ex) { ex.ambigDiff(null). } }";
    let l_amb_diff = labels_after(s_amb_diff, "ex.ambigDiff(null).", &sym_idx, &cp);
    assert!(l_amb_diff.iter().any(|l| l == "public"), "expected basic_completions fallback: {l_amb_diff:?}");
    assert!(!l_amb_diff.iter().any(|l| l == "toUpperCase"));

    // 10. Static overloaded methods
    let s_stat1 = "public class C { void f() { Example.of(1). } }";
    assert!(labels_after(s_stat1, "Example.of(1).", &sym_idx, &cp).iter().any(|l| l == "toUpperCase"));
    let s_stat2 = "public class C { void f() { Example.of(\"a\"). } }";
    assert!(labels_after(s_stat2, "Example.of(\"a\").", &sym_idx, &cp).iter().any(|l| l == "println"));
}

#[test]
fn external_jar_overloads_and_varargs_resolve_accurately() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();

    let jar_cls = ParsedClassFile {
        fqn: "com.ext.Codec".to_string(),
        simple_name: "Codec".to_string(),
        package: Some("com.ext".to_string()),
        type_params: Vec::new(),
        super_class: Some("java.lang.Object".to_string()),
        generic_super_class: None,
        interfaces: Vec::new(),
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: Vec::new(),
        methods: vec![
            ClassMethodInfo {
                name: "decode".to_string(),
                type_params: Vec::new(),
                param_types: vec!["int".to_string()],
                generic_param_types: Vec::new(),
                return_type: "java.lang.String".to_string(),
                generic_return_type: None,
                descriptor: "(I)Ljava/lang/String;".to_string(),
                is_public: true,
                is_protected: false,
                is_private: false,
                is_static: false,
                is_varargs: false,
            },
            ClassMethodInfo {
                name: "decode".to_string(),
                type_params: Vec::new(),
                param_types: vec!["java.lang.String[]".to_string()],
                generic_param_types: Vec::new(),
                return_type: "java.io.PrintStream".to_string(),
                generic_return_type: None,
                descriptor: "([Ljava/lang/String;)Ljava/io/PrintStream;".to_string(),
                is_public: true,
                is_protected: false,
                is_private: false,
                is_static: false,
                is_varargs: true,
            },
        ],
    };
    cp.insert_jar_classes(&PathBuf::from("codec.jar"), vec![jar_cls]);

    let src_int = "import com.ext.Codec; public class U { void f(Codec c) { c.decode(5). } }";
    assert!(labels_after(src_int, "c.decode(5).", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    let src_va = "import com.ext.Codec; public class U { void f(Codec c) { c.decode(\"a\", \"b\"). } }";
    assert!(labels_after(src_va, "c.decode(\"a\", \"b\").", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));
}

#[test]
fn unqualified_inherited_method_chains_and_visibility_and_cycle_safety() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    add_file(
        &vfs,
        &sym_idx,
        "file:///Base.java",
        concat!(
            "public class Base {\n",
            "    public String getName() { return \"\"; }\n",
            "    public String pick(int x) { return \"\"; }\n",
            "    public java.io.PrintStream pick(String s) { return null; }\n",
            "    private String secret() { return \"\"; }\n",
            "}\n",
        ),
    );
    add_file(
        &vfs,
        &sym_idx,
        "file:///IfaceA.java",
        "public interface IfaceA { String fromA(); }\n",
    );
    add_file(
        &vfs,
        &sym_idx,
        "file:///IfaceB.java",
        "public interface IfaceB { java.io.PrintStream fromB(); }\n",
    );
    add_file(
        &vfs,
        &sym_idx,
        "file:///Mid.java",
        "public class Mid extends Base implements IfaceA, IfaceB { }\n",
    );

    // 1. Multi-level + cross-file + multiple interfaces + overloads
    let child_src = concat!(
        "public class Child extends Mid {\n",
        "    void test() {\n",
        "        getName().trim().;\n",
        "        fromA().;\n",
        "        fromB().;\n",
        "        pick(\"hi\").;\n",
        "        secret().\n",
        "    }\n",
        "}\n",
    );
    assert!(labels_after(child_src, "getName().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(child_src, "fromA().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "length"));
    assert!(labels_after(child_src, "fromB().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));
    assert!(labels_after(child_src, "pick(\"hi\").", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));

    // Private parent method MUST NOT resolve in Child
    let secret_labels = labels_after(child_src, "secret().", &sym_idx, &cp);
    assert!(secret_labels.iter().any(|l| l == "public"), "{secret_labels:?}");
    assert!(!secret_labels.iter().any(|l| l == "toUpperCase"));

    // 2. Unqualified inherited JDK method (`ChildJdk extends java.util.ArrayList`)
    let jdk_child = concat!(
        "import java.util.ArrayList;\n",
        "public class ChildJdk extends ArrayList<String> {\n",
        "    void test() { toString(). }\n",
        "}\n",
    );
    assert!(labels_after(jdk_child, "toString().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 3. Cyclic inheritance must not hang or overflow
    add_file(&vfs, &sym_idx, "file:///CycA.java", "public class CycA extends CycB {}");
    add_file(&vfs, &sym_idx, "file:///CycB.java", "public class CycB extends CycA {}");
    let cyc_src = "public class CycSub extends CycA { void f() { missing(). } }";
    let cyc_labels = labels_after(cyc_src, "missing().", &sym_idx, &cp);
    assert!(cyc_labels.iter().any(|l| l == "public"));
}

#[test]
fn method_names_without_parens_are_never_treated_as_field_access() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    add_file(
        &vfs,
        &sym_idx,
        "file:///Repo.java",
        concat!(
            "public class Repo {\n",
            "    public static final String DEFAULT_NAME = \"x\";\n",
            "    public String owner;\n",
            "    public String findOwner() { return owner; }\n",
            "}\n",
        ),
    );
    add_file(
        &vfs,
        &sym_idx,
        "file:///Color.java",
        "public enum Color { RED, BLUE; public String hex; }\n",
    );

    // Valid field, static field, and enum constant
    assert!(labels_after("class U { void f(Repo r) { r.owner. } }", "r.owner.", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after("class U { void f() { Repo.DEFAULT_NAME. } }", "Repo.DEFAULT_NAME.", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after("class U { void f() { Color.RED. } }", "Color.RED.", &sym_idx, &cp)
        .iter()
        .any(|l| l == "hex"));

    // Method without parens MUST NOT resolve
    let no_parens = "class U { void f(Repo r) { r.findOwner. } }";
    let no_parens_labels = labels_after(no_parens, "r.findOwner.", &sym_idx, &cp);
    assert!(no_parens_labels.iter().any(|l| l == "public"), "{no_parens_labels:?}");
    assert!(!no_parens_labels.iter().any(|l| l == "toUpperCase"));

    // Incomplete method call `r.findOwner(.` MUST NOT resolve
    let incomplete = "class U { void f(Repo r) { r.findOwner(. } }";
    let inc_labels = labels_after(incomplete, "r.findOwner(.", &sym_idx, &cp);
    assert!(inc_labels.iter().any(|l| l == "public"), "{inc_labels:?}");
    assert!(!inc_labels.iter().any(|l| l == "toUpperCase"));

    // Method WITH parens resolves
    assert!(labels_after("class U { void f(Repo r) { r.findOwner(). } }", "r.findOwner().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
}

#[test]
fn comment_aware_scanner_handles_quotes_parens_commas_and_unterminated_comments() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();

    let src = concat!(
        "public class C {\n",
        "    String helper(String a, String b) { return a; }\n",
        "    void f() {\n",
        "        helper(\n",
        "            // line comment with ' and \" and ) and ,\n",
        "            \"http://example.com /* keep */\",\n",
        "            /* block comment with ' and \" and ), */\n",
        "            \"escaped \\\"quote\\\"\"\n",
        "        ).trim().\n",
        "    }\n",
        "}\n",
    );
    let labels = labels_after(src, ").trim().", &sym_idx, &cp);
    assert!(labels.iter().any(|l| l == "toUpperCase"), "{labels:?}");

    // Inside a comment, dot completion must NOT trigger
    let in_comment = "public class C { void f(String s) { // s.\n } }";
    let c_labels = labels_after(in_comment, "// s.", &sym_idx, &cp);
    assert!(c_labels.iter().any(|l| l == "public"), "{c_labels:?}");
    assert!(!c_labels.iter().any(|l| l == "toUpperCase"));
}

#[test]
fn generic_outer_inner_constructors_and_unicode_identifiers() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    add_file(
        &vfs,
        &sym_idx,
        "file:///Outer.java",
        concat!(
            "public class Outer<A> {\n",
            "    public static class Inner<B> {\n",
            "        public String tag() { return \"\"; }\n",
            "    }\n",
            "}\n",
        ),
    );

    // 1. `new Outer<A>.Inner<B>().tag().` and whitespace/nested generics
    let s1 = "public class U { void f() { new Outer<String>.Inner<Integer>().tag(). } }";
    assert!(labels_after(s1, "tag().", &sym_idx, &cp).iter().any(|l| l == "toUpperCase"));

    let s2 = "import java.util.Map; import java.util.List; public class U { void f() { new Outer < Map < String , List < Integer > > > . Inner < String > ( ) .tag(). } }";
    assert!(labels_after(s2, ".tag().", &sym_idx, &cp).iter().any(|l| l == "toUpperCase"));

    // 2. Malformed & excessively nested generic syntax (> 64 `<`) must not panic
    let bad = "public class U { void f() { new Outer<String(). } }";
    assert!(labels_after(bad, "Outer<String().", &sym_idx, &cp).iter().any(|l| l == "public"));

    let deep = format!("public class U {{ void f() {{ new Outer{}String{}(). }} }}", "<".repeat(70), ">".repeat(70));
    assert!(labels_after(&deep, "().", &sym_idx, &cp).iter().any(|l| l == "public"));

    // 3. Unicode identifiers (accented, Greek, combining mark, $, _) + emoji rejection
    let uni1 = "public class U { void f(String café$) { café$.trim(). } }";
    let uni2 = "public class U { void f(String αβγ_1) { αβγ_1.trim(). } }";
    let uni3 = "public class U { void f(String e\u{0301}x) { e\u{0301}x.trim(). } }";
    assert!(labels_after(uni1, "café$.trim().", &sym_idx, &cp).iter().any(|l| l == "toUpperCase"));
    assert!(labels_after(uni2, "αβγ_1.trim().", &sym_idx, &cp).iter().any(|l| l == "toUpperCase"));
    assert!(labels_after(uni3, "e\u{0301}x.trim().", &sym_idx, &cp).iter().any(|l| l == "toUpperCase"));

    let emoji = "public class U { void f() { 🚀. } }";
    assert!(labels_after(emoji, "🚀.", &sym_idx, &cp).iter().any(|l| l == "public"));
}

#[test]
fn void_and_primitive_return_types_do_not_produce_member_completions() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();

    let src_void = "public class Demo { void f() { System.out.println(\"hi\"). } }";
    let labels_void = labels_after(src_void, "println(\"hi\").", &sym_idx, &cp);
    assert!(labels_void.iter().any(|l| l == "public"), "{labels_void:?}");
    assert!(!labels_void.iter().any(|l| l == "print"));

    let src_int = "public class Demo { void f(String s) { s.length(). } }";
    let labels_int = labels_after(src_int, "s.length().", &sym_idx, &cp);
    assert!(labels_int.iter().any(|l| l == "public"), "{labels_int:?}");
    assert!(!labels_int.iter().any(|l| l == "substring"));
}

#[test]
fn real_jdk_chained_string_builder_smoke_test_if_installed() {
    let Some(jdk) = discover_jdk(&JdkConfig::default()) else {
        if std::env::var_os("KYNORA_REQUIRE_HOST_JDK").is_some() {
            panic!("KYNORA_REQUIRE_HOST_JDK is set, but no host JDK 9+ was discovered");
        }
        eprintln!(
            "[SKIPPED] real_jdk_chained_string_builder_smoke_test_if_installed: no host JDK 9+ found."
        );
        return;
    };
    let cp = ClasspathIndex::new_with_fallback_jdk();
    cp.attach_jdk(Arc::new(JdkIndex::from_installation(jdk)));
    let sym_idx = SymbolIndex::new();

    let src = "public class Demo { void f() { new StringBuilder(\"hi\").append(\"!\"). } }";
    let labels = labels_after(src, "append(\"!\").", &sym_idx, &cp);
    assert!(labels.iter().any(|l| l == "toString"), "{labels:?}");
    assert!(labels.iter().any(|l| l == "reverse"), "{labels:?}");
}

#[test]
fn unqualified_static_calls_in_instance_and_static_contexts_and_static_imports() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    // A & C & D: Static and instance calls inside instance vs static context
    let ex_src = concat!(
        "public class Example {\n",
        "    static String helper() { return \"\"; }\n",
        "    String inst() { return \"\"; }\n",
        "    void test() {\n",
        "        helper().trim().;\n",
        "        inst().trim().\n",
        "    }\n",
        "    static void sTest() {\n",
        "        helper().trim().;\n",
        "        inst().\n",
        "    }\n",
        "}\n",
    );
    assert!(labels_after(ex_src, "void test() {\n        helper().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(ex_src, "inst().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(ex_src, "static void sTest() {\n        helper().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    // Static context must NOT invoke instance method `inst()`
    let static_inst = labels_after(ex_src, "        inst().\n", &sym_idx, &cp);
    assert!(static_inst.iter().any(|l| l == "public"), "{static_inst:?}");
    assert!(!static_inst.iter().any(|l| l == "toUpperCase"));

    // B: Static inherited call from an instance method
    add_file(
        &vfs,
        &sym_idx,
        "file:///ParentStatic.java",
        "public class ParentStatic { public static String helper() { return \"\"; } }\n",
    );
    let child_src = concat!(
        "public class ChildStatic extends ParentStatic {\n",
        "    void test() { helper().trim(). }\n",
        "}\n",
    );
    assert!(labels_after(child_src, "helper().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // E: Explicit static imported method
    add_file(
        &vfs,
        &sym_idx,
        "file:///some/package/Helpers.java",
        "package some.package;\npublic class Helpers { public static String format() { return \"\"; } }\n",
    );
    let imp_src = concat!(
        "import static some.package.Helpers.format;\n",
        "public class ImpUser {\n",
        "    void test() { format().trim(). }\n",
        "}\n",
    );
    assert!(labels_after(imp_src, "format().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // F: Ambiguous static wildcard imports with different return types must suppress inference
    add_file(
        &vfs,
        &sym_idx,
        "file:///pkg/a/Alpha.java",
        "package pkg.a;\npublic class Alpha { public static String clash() { return \"\"; } }\n",
    );
    add_file(
        &vfs,
        &sym_idx,
        "file:///pkg/b/Beta.java",
        "package pkg.b;\npublic class Beta { public static java.io.PrintStream clash() { return null; } }\n",
    );
    let amb_src = concat!(
        "import static pkg.a.Alpha.*;\n",
        "import static pkg.b.Beta.*;\n",
        "public class AmbUser {\n",
        "    void test() { clash(). }\n",
        "}\n",
    );
    let amb_labels = labels_after(amb_src, "clash().", &sym_idx, &cp);
    assert!(amb_labels.iter().any(|l| l == "public"), "{amb_labels:?}");
    assert!(!amb_labels.iter().any(|l| l == "toUpperCase"));
    assert!(!amb_labels.iter().any(|l| l == "println"));
}

#[test]
fn explicit_and_wildcard_static_import_ambiguity_and_disambiguation() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    add_file(
        &vfs,
        &sym_idx,
        "file:///imp/a/Alpha.java",
        concat!(
            "package imp.a;\n",
            "public class Alpha {\n",
            "    public static String format() { return \"\"; }\n",
            "    public static String sameRet() { return \"\"; }\n",
            "    public static String overloaded(int x) { return \"\"; }\n",
            "}\n",
        ),
    );
    add_file(
        &vfs,
        &sym_idx,
        "file:///imp/b/Beta.java",
        concat!(
            "package imp.b;\n",
            "public class Beta {\n",
            "    public static java.io.PrintStream format() { return null; }\n",
            "    public static String sameRet() { return \"\"; }\n",
            "    public static java.io.PrintStream overloaded(String s) { return null; }\n",
            "}\n",
        ),
    );

    // 1. Explicit static imports with identical params and DIFFERENT return types -> MUST suppress
    let amb_explicit = concat!(
        "import static imp.a.Alpha.format;\n",
        "import static imp.b.Beta.format;\n",
        "public class U { void f() { format(). } }\n",
    );
    let l_amb = labels_after(amb_explicit, "format().", &sym_idx, &cp);
    assert!(l_amb.iter().any(|l| l == "public"), "{l_amb:?}");
    assert!(!l_amb.iter().any(|l| l == "toUpperCase"));
    assert!(!l_amb.iter().any(|l| l == "println"));

    // 2. Explicit static imports with SAME return type -> safe to return String
    let same_explicit = concat!(
        "import static imp.a.Alpha.sameRet;\n",
        "import static imp.b.Beta.sameRet;\n",
        "public class U { void f() { sameRet(). } }\n",
    );
    assert!(labels_after(same_explicit, "sameRet().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 3. Explicit static imports with DIFFERENT parameter signatures -> disambiguates by arg
    let diff_sig1 = concat!(
        "import static imp.a.Alpha.overloaded;\n",
        "import static imp.b.Beta.overloaded;\n",
        "public class U { void f() { overloaded(1). } }\n",
    );
    let diff_sig2 = concat!(
        "import static imp.a.Alpha.overloaded;\n",
        "import static imp.b.Beta.overloaded;\n",
        "public class U { void f() { overloaded(\"x\"). } }\n",
    );
    assert!(labels_after(diff_sig1, "overloaded(1).", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(diff_sig2, "overloaded(\"x\").", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));

    // 4. Explicit static import takes precedence over wildcard static import (JLS §6.4.1)
    let exp_over_wc = concat!(
        "import static imp.a.Alpha.format;\n",
        "import static imp.b.Beta.*;\n",
        "public class U { void f() { format(). } }\n",
    );
    assert!(labels_after(exp_over_wc, "format().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 5. External classpath static import (`java.lang.String.valueOf`)
    let jdk_stat = concat!(
        "import static java.lang.String.valueOf;\n",
        "public class U { void f() { valueOf(1).trim(). } }\n",
    );
    assert!(labels_after(jdk_stat, "valueOf(1).trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
}

#[test]
fn strict_numeric_string_and_char_literal_validation() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    add_file(
        &vfs,
        &sym_idx,
        "file:///LitOverload.java",
        concat!(
            "public class LitOverload {\n",
            "    public String pick(int x) { return \"\"; }\n",
            "    public java.io.PrintStream pick(double x) { return null; }\n",
            "    public String pickLong(long x) { return \"\"; }\n",
            "    public java.io.PrintStream pickLong(String x) { return null; }\n",
            "    public String strOrInt(String s) { return s; }\n",
            "    public java.io.PrintStream strOrInt(int x) { return null; }\n",
            "    public String charOrBool(char c) { return \"\"; }\n",
            "    public java.io.PrintStream charOrBool(boolean b) { return null; }\n",
            "}\n",
        ),
    );

    // Valid integer literals -> pick(int) -> String
    for lit in ["42", "-42", "+42", "1_000", "1__0", "0xFF", "0b1010", "077"] {
        let src = format!("class U {{ void f(LitOverload n) {{ n.pick({lit}). }} }}");
        let marker = format!("n.pick({lit}).");
        assert!(
            labels_after(&src, &marker, &sym_idx, &cp)
                .iter()
                .any(|l| l == "toUpperCase"),
            "expected String for int literal `{lit}`"
        );
    }

    // Valid long literal `42L` -> pickLong(long) -> String
    assert!(
        labels_after(
            "class U { void f(LitOverload n) { n.pickLong(42L). } }",
            "n.pickLong(42L).",
            &sym_idx,
            &cp
        )
        .iter()
        .any(|l| l == "toUpperCase")
    );

    // Valid floating-point literals -> pick(double) -> PrintStream
    for lit in ["1.5", ".5", "1.", "1e5", "1.5e-3", "2.5F", "3.14D"] {
        let src = format!("class U {{ void f(LitOverload n) {{ n.pick({lit}). }} }}");
        let marker = format!("n.pick({lit}).");
        assert!(
            labels_after(&src, &marker, &sym_idx, &cp)
                .iter()
                .any(|l| l == "println"),
            "expected PrintStream for float/double literal `{lit}`"
        );
    }

    // Invalid numeric tokens & arithmetic expressions -> Unknown (suppressed as ambiguous)
    for bad in [
        "_1", "1_", "0x", "0x_G", "0b", "0b102", "08", "1e", "1e+", "1.2.3", "1+2", "1-2", "--5",
    ] {
        let src = format!("class U {{ void f(LitOverload n) {{ n.pick({bad}). }} }}");
        let marker = format!("n.pick({bad}).");
        let labels = labels_after(&src, &marker, &sym_idx, &cp);
        assert!(
            labels.iter().any(|l| l == "public"),
            "expected ambiguous fallback for `{bad}`: {labels:?}"
        );
        assert!(!labels.iter().any(|l| l == "println"));
        assert!(!labels.iter().any(|l| l == "toUpperCase"));
    }

    // Valid single string literals -> strOrInt(String) -> String
    for s_lit in [r#""hello""#, r#""""#, r#""hello \"world\"""#, r#""a\\b""#] {
        let src = format!("class U {{ void f(LitOverload n) {{ n.strOrInt({s_lit}). }} }}");
        let marker = format!("n.strOrInt({s_lit}).");
        assert!(
            labels_after(&src, &marker, &sym_idx, &cp)
                .iter()
                .any(|l| l == "toUpperCase"),
            "expected String for `{s_lit}`"
        );
    }

    // Compound & unterminated string expressions MUST NOT be classified as one StringLit
    for compound in [r#""a" + "b""#, r#""hello" + x"#] {
        let src =
            format!("class U {{ void f(LitOverload n, String x) {{ n.strOrInt({compound}). }} }}");
        let marker = format!("n.strOrInt({compound}).");
        let labels = labels_after(&src, &marker, &sym_idx, &cp);
        assert!(
            labels.iter().any(|l| l == "public"),
            "expected fallback for compound string `{compound}`: {labels:?}"
        );
        assert!(!labels.iter().any(|l| l == "toUpperCase"));
    }

    // Valid char literals (standard, Unicode \uXXXX, octal \0..\377) -> charOrBool(char) -> String
    for ch_lit in [
        r"'a'",
        r"'\n'",
        r"'\''",
        r"'\\'",
        r"'\u0041'",
        r"'\0'",
        r"'\77'",
        r"'\377'",
    ] {
        let src = format!("class U {{ void f(LitOverload n) {{ n.charOrBool({ch_lit}). }} }}");
        let marker = format!("n.charOrBool({ch_lit}).");
        assert!(
            labels_after(&src, &marker, &sym_idx, &cp)
                .iter()
                .any(|l| l == "toUpperCase"),
            "expected String for char literal `{ch_lit}`"
        );
    }

    // Invalid char escapes, extra-digit \u00410, octal > 377, empty, and compound char expressions
    for bad_ch in [
        r"'\u00410'",
        r"'\u004'",
        r"'\u004G'",
        r"'\z'",
        r"'\400'",
        r"'\8'",
        r"''",
        r"'a' + 'b'",
    ] {
        let src = format!("class U {{ void f(LitOverload n) {{ n.charOrBool({bad_ch}). }} }}");
        let marker = format!("n.charOrBool({bad_ch}).");
        let labels = labels_after(&src, &marker, &sym_idx, &cp);
        assert!(
            labels.iter().any(|l| l == "public"),
            "expected ambiguous fallback for invalid char `{bad_ch}`: {labels:?}"
        );
        assert!(!labels.iter().any(|l| l == "toUpperCase"));
    }
}

#[test]
fn java_text_blocks_comply_with_jls_lf_crlf_and_reject_single_line() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();

    // 1. Valid LF text block with //, /* ... */, "quotes", and escaped \"""
    let src_lf = concat!(
        "public class TB {\n",
        "    String helper(String s, int n) { return s; }\n",
        "    void f() {\n",
        "        String text = \"\"\"\n",
        "            // not a comment\n",
        "            /* not a comment */\n",
        "            \"quotes\" and \\\"\"\"\n",
        "            \"\"\";\n",
        "        text.trim().;\n",
        "        \"\"\"\nhello // /* \"quotes\"\n\"\"\".trim().;\n",
        "        helper(\"\"\"\na, b) // /*\n\"\"\", 1).trim().\n",
        "    }\n",
        "}\n",
    );
    assert!(labels_after(src_lf, "text.trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(src_lf, "\"\"\"\nhello // /* \"quotes\"\n\"\"\".trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(src_lf, "helper(\"\"\"\na, b) // /*\n\"\"\", 1).trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 2. Valid CRLF text block (with permitted horizontal whitespace after opening """)
    let src_crlf = "public class TB {\r\n    void f() {\r\n        \"\"\"   \r\nhello // /*\r\n\"\"\".trim().\r\n    }\r\n}\r\n";
    assert!(labels_after(src_crlf, "\"\"\".trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 3. Invalid single-line text block MUST be rejected
    let src_single = "public class TB { void f() { \"\"\"hello\"\"\".trim(). } }";
    let l_single = labels_after(src_single, "\"\"\"hello\"\"\".trim().", &sym_idx, &cp);
    assert!(l_single.iter().any(|l| l == "public"), "{l_single:?}");
    assert!(!l_single.iter().any(|l| l == "toUpperCase"));

    // 4. Cursor inside an unterminated text block must NOT produce dot completions
    let src_inside = "public class TB { void f(String s) { String x = \"\"\"\n // s.\n";
    let labels_inside = labels_after(src_inside, "// s.", &sym_idx, &cp);
    assert!(labels_inside.iter().any(|l| l == "public"), "{labels_inside:?}");
    assert!(!labels_inside.iter().any(|l| l == "toUpperCase"));
}

#[test]
fn invalid_triple_quote_scanner_recovers_safely_without_false_inference() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();

    // 1. Invalid single-line triple quotes with quotes, apostrophes, //, /* ... */ followed by valid code
    let src_rec = concat!(
        "public class TQ {\n",
        "    void f(String s) {\n",
        "        String ok1 = \"before\";\n",
        "        String bad1 = \"\"\"a \"b\" 'c' // not comment /* not block */\"\"\";\n",
        "        String ok2 = \"after\";\n",
        "        s.trim().\n",
        "    }\n",
        "}\n",
    );
    assert!(labels_after(src_rec, "s.trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 2. Invalid triple quotes with no closing delimiter on line 1 must not corrupt line 2,
    // and cursor inside unclosed triple quote must not produce dot completions
    let src_unclosed = concat!(
        "public class TQ {\n",
        "    void f(String s) {\n",
        "        String x = \"\"\"unclosed // s.\n",
        "        s.trim().\n",
        "    }\n",
        "}\n",
    );
    let inside_bad = labels_after(src_unclosed, "unclosed // s.", &sym_idx, &cp);
    assert!(inside_bad.iter().any(|l| l == "public"), "{inside_bad:?}");
    assert!(!inside_bad.iter().any(|l| l == "toUpperCase"));

    assert!(labels_after(src_unclosed, "s.trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 3. Invalid single-line triple quotes cannot act as a valid String receiver
    let src_bad_recv = "public class TQ { void f() { \"\"\"a \"b\" c\"\"\".trim(). } }";
    let l_bad = labels_after(src_bad_recv, "\"\"\".trim().", &sym_idx, &cp);
    assert!(l_bad.iter().any(|l| l == "public"), "{l_bad:?}");
    assert!(!l_bad.iter().any(|l| l == "toUpperCase"));
}

#[test]
fn cross_source_static_import_ambiguity_between_project_and_jar() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    add_file(
        &vfs,
        &sym_idx,
        "file:///app/ProjectHelpers.java",
        concat!(
            "package app;\n",
            "public class ProjectHelpers {\n",
            "    public static String format(int value) { return \"\"; }\n",
            "    public static String same(int value) { return \"\"; }\n",
            "    public static String diffParam(int value) { return \"\"; }\n",
            "}\n",
        ),
    );

    let ext_jar_cls = ParsedClassFile {
        fqn: "external.ExternalHelpers".to_string(),
        simple_name: "ExternalHelpers".to_string(),
        package: Some("external".to_string()),
        type_params: Vec::new(),
        super_class: Some("java.lang.Object".to_string()),
        generic_super_class: None,
        interfaces: Vec::new(),
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: Vec::new(),
        methods: vec![
            ClassMethodInfo {
                name: "format".to_string(),
                type_params: Vec::new(),
                param_types: vec!["int".to_string()],
                generic_param_types: Vec::new(),
                return_type: "java.lang.Integer".to_string(),
                generic_return_type: None,
                descriptor: "(I)Ljava/lang/Integer;".to_string(),
                is_public: true,
                is_protected: false,
                is_private: false,
                is_static: true,
                is_varargs: false,
            },
            ClassMethodInfo {
                name: "same".to_string(),
                type_params: Vec::new(),
                param_types: vec!["int".to_string()],
                generic_param_types: Vec::new(),
                return_type: "java.lang.String".to_string(),
                generic_return_type: None,
                descriptor: "(I)Ljava/lang/String;".to_string(),
                is_public: true,
                is_protected: false,
                is_private: false,
                is_static: true,
                is_varargs: false,
            },
            ClassMethodInfo {
                name: "diffParam".to_string(),
                type_params: Vec::new(),
                param_types: vec!["java.lang.String".to_string()],
                generic_param_types: Vec::new(),
                return_type: "java.io.PrintStream".to_string(),
                generic_return_type: None,
                descriptor: "(Ljava/lang/String;)Ljava/io/PrintStream;".to_string(),
                is_public: true,
                is_protected: false,
                is_private: false,
                is_static: true,
                is_varargs: false,
            },
        ],
    };
    cp.insert_jar_classes(&PathBuf::from("ext_helpers.jar"), vec![ext_jar_cls]);

    // 1. Explicit project static import vs explicit external JAR static import with differing return types -> suppress
    let amb_explicit = concat!(
        "import static app.ProjectHelpers.format;\n",
        "import static external.ExternalHelpers.format;\n",
        "public class U { void f() { format(10). } }\n",
    );
    let l1 = labels_after(amb_explicit, "format(10).", &sym_idx, &cp);
    assert!(l1.iter().any(|l| l == "public"), "{l1:?}");
    assert!(!l1.iter().any(|l| l == "toUpperCase"));

    // 2. Explicit project static import overrides wildcard external static import (JLS §6.4.1)
    let exp_vs_wc = concat!(
        "import static app.ProjectHelpers.format;\n",
        "import static external.ExternalHelpers.*;\n",
        "public class U { void f() { format(10). } }\n",
    );
    assert!(labels_after(exp_vs_wc, "format(10).", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 3. Two wildcard static imports (project + external JAR) with differing return types -> suppress
    let wc_fmt = concat!(
        "import static app.ProjectHelpers.*;\n",
        "import static external.ExternalHelpers.*;\n",
        "public class U { void f() { format(10). } }\n",
    );
    let wc_same = concat!(
        "import static app.ProjectHelpers.*;\n",
        "import static external.ExternalHelpers.*;\n",
        "public class U { void f() { same(10). } }\n",
    );
    let wc_diff = concat!(
        "import static app.ProjectHelpers.*;\n",
        "import static external.ExternalHelpers.*;\n",
        "public class U { void f() { diffParam(\"a\"). } }\n",
    );
    let l_amb_wc = labels_after(wc_fmt, "format(10).", &sym_idx, &cp);
    assert!(l_amb_wc.iter().any(|l| l == "public"), "{l_amb_wc:?}");
    assert!(!l_amb_wc.iter().any(|l| l == "toUpperCase"));

    // 4. Same-return-type cross-source candidates -> safe String
    assert!(labels_after(wc_same, "same(10).", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 5. Different-parameter-signature cross-source candidates -> unambiguous PrintStream
    assert!(labels_after(wc_diff, "diffParam(\"a\").", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));
}

#[test]
fn static_nested_inner_anonymous_and_lambda_enclosing_contexts() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    add_file(
        &vfs,
        &sym_idx,
        "file:///ParentAnon.java",
        "public class ParentAnon { public String getName() { return \"\"; } }\n",
    );

    let src = concat!(
        "public class Outer {\n",
        "    String outerInstanceMethod() { return \"\"; }\n",
        "    static String outerStaticMethod() { return \"\"; }\n",
        "    static class Nested {\n",
        "        void test() {\n",
        "            outerStaticMethod().trim().;\n",
        "            outerInstanceMethod().;\n",
        "            Runnable r = () -> { outerStaticMethod().trim(). };\n",
        "        }\n",
        "    }\n",
        "    class Inner {\n",
        "        void test() {\n",
        "            outerInstanceMethod().trim().\n",
        "        }\n",
        "    }\n",
        "    static void staticFactory() {\n",
        "        ParentAnon p = new ParentAnon() {\n",
        "            void inspect() {\n",
        "                getName().trim().;\n",
        "                outerInstanceMethod().\n",
        "            }\n",
        "        };\n",
        "    }\n",
        "    void instanceFactory() {\n",
        "        ParentAnon p = new ParentAnon() {\n",
        "            void inspect() {\n",
        "                getName().trim().;\n",
        "                outerInstanceMethod().trim().\n",
        "            }\n",
        "        };\n",
        "    }\n",
        "}\n",
    );

    // 1. Static nested class can call outerStaticMethod(), NOT outerInstanceMethod()
    assert!(labels_after(
        src,
        "static class Nested {\n        void test() {\n            outerStaticMethod().trim().",
        &sym_idx,
        &cp
    )
    .iter()
    .any(|l| l == "toUpperCase"));

    let nested_inst = labels_after(
        src,
        "outerStaticMethod().trim().;\n            outerInstanceMethod().",
        &sym_idx,
        &cp,
    );
    assert!(nested_inst.iter().any(|l| l == "public"), "{nested_inst:?}");
    assert!(!nested_inst.iter().any(|l| l == "toUpperCase"));

    // 2. Lambda inside static nested class
    assert!(labels_after(src, "Runnable r = () -> { outerStaticMethod().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 3. Non-static inner class can call outerInstanceMethod()
    assert!(labels_after(
        src,
        "class Inner {\n        void test() {\n            outerInstanceMethod().trim().",
        &sym_idx,
        &cp
    )
    .iter()
    .any(|l| l == "toUpperCase"));

    // 4. Anonymous class inside static method can call ParentAnon.getName(), NOT Outer.outerInstanceMethod()
    let static_anon_src = concat!(
        "public class Outer {\n",
        "    String outerInstanceMethod() { return \"\"; }\n",
        "    static void staticFactory() {\n",
        "        ParentAnon p = new ParentAnon() {\n",
        "            void inspect() {\n",
        "                getName().trim().;\n",
        "                outerInstanceMethod().\n",
        "            }\n",
        "        };\n",
        "    }\n",
        "}\n",
    );
    assert!(labels_after(
        static_anon_src,
        "getName().trim().",
        &sym_idx,
        &cp
    )
    .iter()
    .any(|l| l == "toUpperCase"));

    let anon_static_leak = labels_after(
        static_anon_src,
        "outerInstanceMethod().",
        &sym_idx,
        &cp,
    );
    assert!(anon_static_leak.iter().any(|l| l == "public"));
    assert!(!anon_static_leak.iter().any(|l| l == "toUpperCase"));

    // 5. Anonymous class inside instance method can call both getName() and outerInstanceMethod()
    assert!(labels_after(
        src,
        "void instanceFactory() {\n        ParentAnon p = new ParentAnon() {\n            void inspect() {\n                getName().trim().",
        &sym_idx,
        &cp
    )
    .iter()
    .any(|l| l == "toUpperCase"));
    assert!(labels_after(
        src,
        "void instanceFactory() {\n        ParentAnon p = new ParentAnon() {\n            void inspect() {\n                getName().trim().;\n                outerInstanceMethod().trim().",
        &sym_idx,
        &cp
    )
    .iter()
    .any(|l| l == "toUpperCase"));
}

#[test]
fn hex_floating_point_literals_and_jls_unicode_char_escapes() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    add_file(
        &vfs,
        &sym_idx,
        "file:///HexAndChar.java",
        concat!(
            "public class HexAndChar {\n",
            "    public String fp(float f) { return \"\"; }\n",
            "    public java.io.PrintStream fp(double d) { return null; }\n",
            "    public String ch(char c) { return \"\"; }\n",
            "    public java.io.PrintStream ch(boolean b) { return null; }\n",
            "}\n",
        ),
    );

    // Valid hex floats -> DoubleLit (PrintStream) vs FloatLit (String)
    for d_lit in ["0x1.0p2", "0X1P-2", "0x.8p1", "0x1.p2", "0x1.0P+2", "0x1.0p2D"] {
        let src = format!("class U {{ void f(HexAndChar h) {{ h.fp({d_lit}). }} }}");
        let marker = format!("h.fp({d_lit}).");
        assert!(
            labels_after(&src, &marker, &sym_idx, &cp)
                .iter()
                .any(|l| l == "println"),
            "expected DoubleLit -> PrintStream for `{d_lit}`"
        );
    }
    assert!(labels_after(
        "class U { void f(HexAndChar h) { h.fp(0x1.0p2F). } }",
        "h.fp(0x1.0p2F).",
        &sym_idx,
        &cp
    )
    .iter()
    .any(|l| l == "toUpperCase"));

    // Invalid hex floats -> Unknown (suppressed as ambiguous)
    for bad_hex in ["0x", "0x.p2", "0x1.0", "0x1.0p", "0x1.0p+", "0x_G", "0x1.0p2xyz"] {
        let src = format!("class U {{ void f(HexAndChar h) {{ h.fp({bad_hex}). }} }}");
        let marker = format!("h.fp({bad_hex}).");
        let l = labels_after(&src, &marker, &sym_idx, &cp);
        assert!(l.iter().any(|x| x == "public"), "expected fallback for `{bad_hex}`: {l:?}");
        assert!(!l.iter().any(|x| x == "println"));
        assert!(!l.iter().any(|x| x == "toUpperCase"));
    }

    // Valid JLS §3.3 Unicode char escapes (ordinary, multiple u's, multi-escape \u005C\u006E, \u005C\u0027)
    for ok_ch in [
        r"'\u0041'",
        r"'\uuu0041'",
        r"'\u005C\u006E'",
        r"'\u005C\u0027'",
    ] {
        let src = format!("class U {{ void f(HexAndChar h) {{ h.ch({ok_ch}). }} }}");
        let marker = format!("h.ch({ok_ch}).");
        assert!(
            labels_after(&src, &marker, &sym_idx, &cp)
                .iter()
                .any(|l| l == "toUpperCase"),
            "expected char overload for `{ok_ch}`"
        );
    }

    // Invalid Unicode char translations (raw quote \u0027, raw LF \u000A, escaped backslash \\u0041, incomplete, compound)
    for bad_ch in [
        r"'\u0027'",
        r"'\u000A'",
        r"'\\u0041'",
        r"'\u00410'",
        r"'\u004'",
        r"'\u004G'",
        r"'a' + 'b'",
    ] {
        let src = format!("class U {{ void f(HexAndChar h) {{ h.ch({bad_ch}). }} }}");
        let marker = format!("h.ch({bad_ch}).");
        let l = labels_after(&src, &marker, &sym_idx, &cp);
        assert!(l.iter().any(|x| x == "public"), "expected fallback for `{bad_ch}`: {l:?}");
        assert!(!l.iter().any(|x| x == "toUpperCase"));
    }
}

#[test]
fn local_classes_own_inherited_collision_nested_variable_and_incremental_update() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    // Top-level `Local` class (collides with local `class Local`) + `Parent` + `Shadowed`
    add_file(
        &vfs,
        &sym_idx,
        "file:///TopLocal.java",
        concat!(
            "public class Local {\n",
            "    public Integer globalMethod() { return 1; }\n",
            "}\n",
        ),
    );
    add_file(
        &vfs,
        &sym_idx,
        "file:///LocalParent.java",
        concat!(
            "public class LocalParent {\n",
            "    public String getName() { return \"\"; }\n",
            "    public java.io.PrintStream parentStream() { return null; }\n",
            "}\n",
        ),
    );
    add_file(
        &vfs,
        &sym_idx,
        "file:///ext/Shadowed.java",
        concat!(
            "package ext;\n",
            "public class Shadowed {\n",
            "    public java.io.PrintStream fromImport() { return null; }\n",
            "}\n",
        ),
    );

    // External JAR base class for local class inheritance
    let jar_base = ParsedClassFile {
        fqn: "jarpkg.JarBase".to_string(),
        simple_name: "JarBase".to_string(),
        package: Some("jarpkg".to_string()),
        type_params: Vec::new(),
        super_class: Some("java.lang.Object".to_string()),
        generic_super_class: None,
        interfaces: Vec::new(),
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: Vec::new(),
        methods: vec![ClassMethodInfo {
            name: "jarMethod".to_string(),
            type_params: Vec::new(),
            param_types: Vec::new(),
            generic_param_types: Vec::new(),
            return_type: "java.lang.String".to_string(),
            generic_return_type: None,
            descriptor: "()Ljava/lang/String;".to_string(),
            is_public: true,
            is_protected: false,
            is_private: false,
            is_static: false,
            is_varargs: false,
        }],
    };
    cp.insert_jar_classes(&PathBuf::from("local_jar.jar"), vec![jar_base]);

    let src = concat!(
        "import ext.Shadowed;\n",
        "import jarpkg.JarBase;\n",
        "public class Outer {\n",
        "    String outerInst() { return \"\"; }\n",
        "    static String outerStatic() { return \"\"; }\n",
        "    void testOwnAndProjectAndCollision() {\n",
        "        class Local extends LocalParent {\n",
        "            String ownStr() { return \"\"; }\n",
        "            void inspect() {\n",
        "                ownStr().trim().;\n",
        "                getName().trim().;\n",
        "                globalMethod().;\n",
        "                outerInst().trim().\n",
        "            }\n",
        "        }\n",
        "    }\n",
        "    void testLocalVarAndNew() {\n",
        "        class Local extends LocalParent {\n",
        "            String ownStr() { return \"\"; }\n",
        "        }\n",
        "        Local local = new Local();\n",
        "        local.ownStr().trim().;\n",
        "        new Local().getName().trim().\n",
        "    }\n",
        "    static void testStaticAndJdkAndJarAndCollision() {\n",
        "        class Local extends StringBuilder {\n",
        "            java.io.PrintStream secondLocal() { return null; }\n",
        "        }\n",
        "        Local l2 = new Local();\n",
        "        l2.secondLocal().\n",
        "        class JarLocal extends JarBase {\n",
        "            void inspect() { jarMethod().trim(). }\n",
        "        }\n",
        "        class Shadowed {\n",
        "            String localOnly() { return \"\"; }\n",
        "            void inspect() { localOnly().trim(). }\n",
        "        }\n",
        "    }\n",
        "    void testNestedLocal() {\n",
        "        class First {\n",
        "            String first() { return \"\"; }\n",
        "            void f() { second(). }\n",
        "            class Inner {\n",
        "                java.io.PrintStream second() { return null; }\n",
        "                void g() { first().trim(). second(). }\n",
        "            }\n",
        "        }\n",
        "    }\n",
        "}\n",
    );

    // 1. Local own method + inherited project method + outer instance inside instance method
    assert!(labels_after(src, "ownStr().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(src, "getName().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(src, "outerInst().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 2. Top-level `Local.globalMethod()` MUST NOT leak into local `Local`
    let leak = labels_after(src, "globalMethod().", &sym_idx, &cp);
    assert!(leak.iter().any(|l| l == "public"), "{leak:?}");
    assert!(!leak.iter().any(|l| l == "toUpperCase"));

    // 3. Variable receiver & `new Local()` receiver
    assert!(labels_after(src, "local.ownStr().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(src, "new Local().getName().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 4. Second `Local` in static method: JDK `StringBuilder` inheritance + `outerStatic()` allowed + `outerInst()` blocked
    let static_jdk_jar_src = concat!(
        "import ext.Shadowed;\n",
        "import jarpkg.JarBase;\n",
        "public class Outer {\n",
        "    String outerInst() { return \"\"; }\n",
        "    static String outerStatic() { return \"\"; }\n",
        "    static void testStaticAndJdkAndJarAndCollision() {\n",
        "        class Local extends StringBuilder {\n",
        "            java.io.PrintStream secondLocal() { return null; }\n",
        "        }\n",
        "        Local l2 = new Local();\n",
        "        l2.secondLocal().;\n",
        "        class JarLocal extends JarBase {\n",
        "            void inspect() { jarMethod().trim(). }\n",
        "        }\n",
        "        class Shadowed {\n",
        "            String localOnly() { return \"\"; }\n",
        "            void inspect() { localOnly().trim(). }\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    let sb_local_src = concat!(
        "public class Outer {\n",
        "    static void testSb() {\n",
        "        class Local extends StringBuilder {\n",
        "            void inspectSb() {\n",
        "                append(\"hello\").reverse().\n",
        "            }\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    assert!(labels_after(sb_local_src, "append(\"hello\").reverse().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toString"));
    let static_outer_src = concat!(
        "public class Outer {\n",
        "    String outerInst() { return \"\"; }\n",
        "    static String outerStatic() { return \"\"; }\n",
        "    static void testStaticOuter() {\n",
        "        class Local {\n",
        "            void inspectOuter() {\n",
        "                outerStatic().trim().;\n",
        "                outerInst().\n",
        "            }\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    assert!(labels_after(static_outer_src, "outerStatic().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    let static_leak = labels_after(static_outer_src, "                outerInst().", &sym_idx, &cp);
    assert!(static_leak.iter().any(|l| l == "public"));
    assert!(!static_leak.iter().any(|l| l == "toUpperCase"));

    // Second `Local` variable `l2` resolves to second `Local`, NOT first `Local` or top-level `Local`
    assert!(labels_after(static_jdk_jar_src, "l2.secondLocal().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));

    // 5. Local class extending external JAR class
    assert!(labels_after(static_jdk_jar_src, "jarMethod().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 6. Local class shadowing an imported type
    assert!(labels_after(static_jdk_jar_src, "localOnly().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 7. Nested local class: `Inner` sees `first()` and `second()`, `First` does NOT see `second()`
    let nested_local_src = concat!(
        "public class Outer {\n",
        "    void testNestedLocal() {\n",
        "        class First {\n",
        "            String first() { return \"\"; }\n",
        "            void f() { second(). }\n",
        "            class Inner {\n",
        "                java.io.PrintStream second() { return null; }\n",
        "                void g() { first().trim().; second(). }\n",
        "            }\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    assert!(labels_after(nested_local_src, "void g() { first().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(nested_local_src, "first().trim().; second().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));
    let inner_leak_src = concat!(
        "public class Outer {\n",
        "    void testNestedLocal() {\n",
        "        class First {\n",
        "            String first() { return \"\"; }\n",
        "            void f() { second(). }\n",
        "            class Inner {\n",
        "                java.io.PrintStream second() { return null; }\n",
        "            }\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    let inner_leak = labels_after(inner_leak_src, "void f() { second().", &sym_idx, &cp);
    assert!(inner_leak.iter().any(|l| l == "public"));
    assert!(!inner_leak.iter().any(|l| l == "println"));

    // 8. Global SymbolIndex must NOT contain `Outer.Local`
    assert!(!sym_idx.has_project_type_fqn("Outer.Local"));

    // 9. Incremental update / deletion of local class does not leak stale symbols
    let updated_src = "public class Outer { void test() { Local l = null; l.globalMethod(). } }";
    let upd_labels = labels_after(updated_src, "l.globalMethod().", &sym_idx, &cp);
    assert!(upd_labels.iter().any(|l| l == "public"));
}

#[test]
fn anonymous_class_own_methods_overrides_and_overloads() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    add_file(
        &vfs,
        &sym_idx,
        "file:///AnonParent.java",
        concat!(
            "public class AnonParent {\n",
            "    public String getName() { return \"\"; }\n",
            "    public String over() { return \"\"; }\n",
            "    public String pick(int x) { return \"\"; }\n",
            "}\n",
        ),
    );

    let src = concat!(
        "public class AnonUser {\n",
        "    String outerInst() { return \"\"; }\n",
        "    static void test() {\n",
        "        AnonParent p = new AnonParent() {\n",
        "            String ownStr() { return \"\"; }\n",
        "            public java.io.PrintStream over() { return null; }\n",
        "            public java.io.PrintStream pick(String s) { return null; }\n",
        "            void inspect() {\n",
        "                ownStr().trim().;\n",
        "                getName().trim().;\n",
        "                over().;\n",
        "                pick(1).;\n",
        "                pick(\"a\").;\n",
        "                outerInst().\n",
        "            }\n",
        "        };\n",
        "    }\n",
        "}\n",
    );

    // 1. Anonymous own method
    assert!(labels_after(src, "ownStr().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 2. Anonymous inherited method
    assert!(labels_after(src, "getName().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 3. Anonymous override of parent method (`over()` returns `PrintStream`, NOT `String`!)
    let over_labels = labels_after(src, "over().", &sym_idx, &cp);
    assert!(over_labels.iter().any(|l| l == "println"), "{over_labels:?}");
    assert!(!over_labels.iter().any(|l| l == "toUpperCase"));

    // 4. Merged own + inherited overloads (`pick(1)` -> `String`, `pick("a")` -> `PrintStream`)
    assert!(labels_after(src, "pick(1).", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(src, "pick(\"a\").", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));

    // 5. Outer instance method must NOT leak into anonymous class inside static method
    let outer_leak = labels_after(src, "outerInst().", &sym_idx, &cp);
    assert!(outer_leak.iter().any(|l| l == "public"));
    assert!(!outer_leak.iter().any(|l| l == "toUpperCase"));
}

#[test]
fn constructor_body_local_classes_and_initializer_blocks() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    add_file(
        &vfs,
        &sym_idx,
        "file:///CtorParent.java",
        "public class CtorParent { public String getName() { return \"\"; } }\n",
    );
    add_file(
        &vfs,
        &sym_idx,
        "file:///CtorTopLocal.java",
        "public class Local { public java.io.PrintStream globalMethod() { return null; } }\n",
    );

    // Tests A, B, C, D, E, F inside constructors + instance & static initializers
    let src = concat!(
        "public class OuterCtor {\n",
        "    {\n",
        "        class InitLocal {\n",
        "            String getName() { return \"\"; }\n",
        "        }\n",
        "        InitLocal iv = new InitLocal();\n",
        "        iv.getName().trim().\n",
        "    }\n",
        "    static {\n",
        "        class StaticInitLocal {\n",
        "            String getName() { return \"\"; }\n",
        "        }\n",
        "        StaticInitLocal sv = new StaticInitLocal();\n",
        "        sv.getName().trim().\n",
        "    }\n",
        "    void beforeDeclTest() {\n",
        "        Local beforeDecl = null;\n",
        "        beforeDecl.globalMethod().;\n",
        "    }\n",
        "    OuterCtor() {\n",
        "        class Local extends CtorParent {\n",
        "            java.io.PrintStream ownPrint() { return null; }\n",
        "            String ownName() { return \"\"; }\n",
        "        }\n",
        "        Local value = new Local();\n",
        "        value.getName().trim().;\n",
        "        value.ownPrint().;\n",
        "        new Local().ownName().trim().;\n",
        "        value.globalMethod().\n",
        "    }\n",
        "    OuterCtor(int x) {\n",
        "        class Local {\n",
        "            java.io.PrintStream otherCtorOnly() { return null; }\n",
        "        }\n",
        "        Local v2 = new Local();\n",
        "        v2.otherCtorOnly().;\n",
        "        v2.ownName().\n",
        "    }\n",
        "    void outsideMethod() {\n",
        "        Local top = new Local();\n",
        "        top.globalMethod().;\n",
        "        top.ownName().\n",
        "    }\n",
        "}\n",
    );

    // Instance initializer & static initializer local classes
    assert!(labels_after(src, "iv.getName().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(src, "sv.getName().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // Test F: Before constructor-local `class Local`, `beforeDecl` resolves to top-level `Local`
    assert!(labels_after(src, "beforeDecl.globalMethod().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));

    // Tests A, B, C, D: Inside constructor 1 after `class Local`
    assert!(labels_after(src, "value.getName().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));
    assert!(labels_after(src, "value.ownPrint().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));
    assert!(labels_after(src, "new Local().ownName().trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // Top-level `Local.globalMethod()` MUST NOT leak into constructor-local `Local`
    let ctor_leak = labels_after(src, "value.globalMethod().", &sym_idx, &cp);
    assert!(ctor_leak.iter().any(|l| l == "public"));
    assert!(!ctor_leak.iter().any(|l| l == "println"));

    // Test E: Second constructor's `Local` is isolated from first constructor's `Local`
    let other_ctor_src = concat!(
        "public class OuterCtor {\n",
        "    OuterCtor(int x) {\n",
        "        class Local {\n",
        "            java.io.PrintStream otherCtorOnly() { return null; }\n",
        "        }\n",
        "        Local v2 = new Local();\n",
        "        v2.otherCtorOnly().;\n",
        "        v2.ownName().\n",
        "    }\n",
        "}\n",
    );
    assert!(labels_after(other_ctor_src, "v2.otherCtorOnly().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));
    let c2_leak = labels_after(other_ctor_src, "v2.ownName().", &sym_idx, &cp);
    assert!(c2_leak.iter().any(|l| l == "public"));
    assert!(!c2_leak.iter().any(|l| l == "toUpperCase"));

    // Test F: Outside constructor, `Local` resolves to top-level `Local`, not constructor-local
    let outside_src = concat!(
        "public class OuterCtor {\n",
        "    void outsideMethod() {\n",
        "        Local top = new Local();\n",
        "        top.globalMethod().;\n",
        "        top.ownName().\n",
        "    }\n",
        "}\n",
    );
    assert!(labels_after(outside_src, "top.globalMethod().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));
    let out_leak = labels_after(outside_src, "top.ownName().", &sym_idx, &cp);
    assert!(out_leak.iter().any(|l| l == "public"));
    assert!(!out_leak.iter().any(|l| l == "toUpperCase"));

    // Global SymbolIndex must NOT contain constructor-local `OuterCtor.Local`
    assert!(!sym_idx.has_project_type_fqn("OuterCtor.Local"));
}

#[test]
fn local_ast_argument_hints_preserve_identity_and_suppress_ambiguity() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();

    let src = concat!(
        "public class LocalArgTest {\n",
        "    void test() {\n",
        "        class Local {\n",
        "            String getName() { return \"\"; }\n",
        "        }\n",
        "        class Helper {\n",
        "            String consume(Local value) { return \"\"; }\n",
        "            java.io.PrintStream consume(String value) { return null; }\n",
        "            String ambig(Local a, Object b) { return \"\"; }\n",
        "            java.io.PrintStream ambig(Local a, CharSequence b) { return null; }\n",
        "        }\n",
        "        Local value = new Local();\n",
        "        Helper helper = new Helper();\n",
        "        helper.consume(value).trim().;\n",
        "        helper.consume(new Local()).trim().;\n",
        "        helper.consume(value.getName()).;\n",
        "        helper.ambig(value, null).\n",
        "    }\n",
        "}\n",
    );

    // 1. `helper.consume(value).trim().` -> String
    assert!(labels_after(src, "helper.consume(value).trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 2. `helper.consume(new Local()).trim().` -> String
    assert!(labels_after(src, "helper.consume(new Local()).trim().", &sym_idx, &cp)
        .iter()
        .any(|l| l == "toUpperCase"));

    // 3. `helper.consume(value.getName()).` -> PrintStream
    assert!(labels_after(src, "helper.consume(value.getName()).", &sym_idx, &cp)
        .iter()
        .any(|l| l == "println"));

    // 4. `helper.ambig(value, null).` -> suppressed (different return types)
    let amb = labels_after(src, "helper.ambig(value, null).", &sym_idx, &cp);
    assert!(amb.iter().any(|l| l == "public"), "{amb:?}");
    assert!(!amb.iter().any(|l| l == "toUpperCase"));
    assert!(!amb.iter().any(|l| l == "println"));
}
