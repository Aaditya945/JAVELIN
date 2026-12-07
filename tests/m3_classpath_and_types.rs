use std::fs::{self, File};
use std::io::Write;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tower_lsp::lsp_types::{HoverContents, Position, Url};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

use kynora_java_engine::classfile::{
    parse_class_bytes, parse_field_descriptor, parse_method_descriptor, ClassFieldInfo,
    ClassMethodInfo, ClassParseError, ParsedClassFile,
};
use kynora_java_engine::classpath::{
    discover_workspace_jars, is_jar_path, normalize_jar_identity, ClassOrigin, ClasspathIndex,
    ReceiverKind, MAX_CLASS_ENTRY_BYTES,
};
use kynora_java_engine::workspace::{
    process_watched_file_event, spawn_jar_indexing, spawn_jar_indexing_with_gate, JarParseGate,
    WorkspaceJarManager,
};
use kynora_java_engine::completion::context_completions;
use kynora_java_engine::index::SymbolIndex;
use kynora_java_engine::line_index::LineIndex;
use kynora_java_engine::parser::parse_java;
use kynora_java_engine::scope::build_file_symbol_model;
use kynora_java_engine::vfs::Vfs;

fn build_class_bytes_with_options(
    internal_name: &str,
    super_internal: &str,
    iface_internal: Option<&str>,
    include_long_cp: bool,
) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes());
    b.extend_from_slice(&52u16.to_be_bytes());

    let mut entries_count: u16 = 9;
    if iface_internal.is_some() {
        entries_count += 2;
    }
    if include_long_cp {
        entries_count += 2; // Long occupies 2 CP slots
    }
    b.extend_from_slice(&entries_count.to_be_bytes());

    let push_utf8 = |buf: &mut Vec<u8>, s: &str| {
        buf.push(1);
        buf.extend_from_slice(&(s.len() as u16).to_be_bytes());
        buf.extend_from_slice(s.as_bytes());
    };
    let push_class = |buf: &mut Vec<u8>, idx: u16| {
        buf.push(7);
        buf.extend_from_slice(&idx.to_be_bytes());
    };

    push_utf8(&mut b, internal_name); // #1
    push_class(&mut b, 1); // #2
    push_utf8(&mut b, super_internal); // #3
    push_class(&mut b, 3); // #4
    push_utf8(&mut b, "version"); // #5
    push_utf8(&mut b, "I"); // #6
    push_utf8(&mut b, "greet"); // #7
    push_utf8(&mut b, "(I)Ljava/lang/String;"); // #8

    let mut next_idx: u16 = 9;
    let iface_class_idx = if let Some(iface) = iface_internal {
        push_utf8(&mut b, iface);
        let utf_idx = next_idx;
        next_idx += 1;
        push_class(&mut b, utf_idx);
        let cls_idx = next_idx;
        Some(cls_idx)
    } else {
        None
    };

    if include_long_cp {
        b.push(5); // CONSTANT_Long (occupies 2 slots)
        b.extend_from_slice(&42i64.to_be_bytes());
    }

    // ACC_PUBLIC | ACC_FINAL = 0x0011
    b.extend_from_slice(&0x0011u16.to_be_bytes());
    b.extend_from_slice(&2u16.to_be_bytes());
    b.extend_from_slice(&4u16.to_be_bytes());
    if let Some(ic) = iface_class_idx {
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&ic.to_be_bytes());
    } else {
        b.extend_from_slice(&0u16.to_be_bytes());
    }

    // fields_count = 1: public int version;
    b.extend_from_slice(&1u16.to_be_bytes());
    b.extend_from_slice(&0x0001u16.to_be_bytes());
    b.extend_from_slice(&5u16.to_be_bytes());
    b.extend_from_slice(&6u16.to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes());

    // methods_count = 1: public String greet(int);
    b.extend_from_slice(&1u16.to_be_bytes());
    b.extend_from_slice(&0x0001u16.to_be_bytes());
    b.extend_from_slice(&7u16.to_be_bytes());
    b.extend_from_slice(&8u16.to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes());

    b.extend_from_slice(&0u16.to_be_bytes());
    b
}

#[test]
fn classfile_handles_malformed_truncated_overflow_and_long_cp() {
    assert_eq!(parse_class_bytes(b"NOPE"), Err(ClassParseError::InvalidMagic));
    assert_eq!(
        parse_class_bytes(&[0xCA, 0xFE, 0xBA, 0xBE, 0x00]),
        Err(ClassParseError::Truncated)
    );

    // Overflowing attribute length (0xFFFF_FFFF) must return Truncated/Overflow, never panic
    let mut bad_attr = build_class_bytes_with_options("com/acme/Bad", "java/lang/Object", None, false);
    // Replace fields[0] attributes_count = 1 with name_idx=1 and length=0xFFFF_FFFF
    let len = bad_attr.len();
    bad_attr.truncate(len - 12); // strip methods + final attrs
    bad_attr.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
    assert!(parse_class_bytes(&bad_attr).is_err());

    // Invalid descriptors return Err
    assert!(parse_field_descriptor("").is_err());
    assert!(parse_field_descriptor("Lmissing/Semicolon").is_err());
    assert!(parse_field_descriptor("[").is_err());
    assert!(parse_method_descriptor("I)V").is_err());
    assert!(parse_method_descriptor("(I").is_err());

    // Valid nested class `Outer$Inner`, interface, access flags, and 2-slot Long CP entry
    let nested_raw = build_class_bytes_with_options(
        "com/acme/Outer$Inner",
        "java/lang/Object",
        Some("java/io/Serializable"),
        true,
    );
    let parsed = parse_class_bytes(&nested_raw).unwrap();
    assert_eq!(parsed.fqn, "com.acme.Outer.Inner");
    assert_eq!(parsed.interfaces, vec!["java.io.Serializable"]);
    assert!(parsed.is_public && parsed.is_final);
}

#[test]
fn jar_indexing_handles_duplicates_multirelease_and_size_limit() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let jar_path = std::env::temp_dir().join(format!("kynora_safe_{nanos}.jar"));
    let raw1 = build_class_bytes_with_options("com/acme/Greeter", "java/lang/Object", None, false);
    let raw2 = build_class_bytes_with_options("com/acme/Greeter", "java/lang/Number", None, false);

    {
        let file = File::create(&jar_path).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.start_file("com/acme/Greeter.class", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(&raw1).unwrap();
        // Multi-release entry must be skipped deterministically
        zip.start_file(
            "META-INF/versions/17/com/acme/FutureOnly.class",
            SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(&raw2).unwrap();
        // Oversized entry (> MAX_CLASS_ENTRY_BYTES) must be rejected safely
        zip.start_file("com/acme/TooBig.class", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(&vec![0u8; MAX_CLASS_ENTRY_BYTES + 8]).unwrap();
        zip.finish().unwrap();
    }

    let cp = ClasspathIndex::new_with_fallback_jdk();
    assert_eq!(cp.index_jar(&jar_path), 1);
    assert_eq!(
        cp.get_class("com.acme.Greeter").unwrap().super_class.as_deref(),
        Some("java.lang.Object")
    );
    assert!(cp.get_class("com.acme.FutureOnly").is_none());
    assert!(cp.get_class("com.acme.TooBig").is_none());

    // Duplicate insertion does NOT silently overwrite existing FQN
    let dup = parse_class_bytes(&raw2).unwrap();
    assert!(!cp.insert_class_if_absent(dup, ClassOrigin::Jar(jar_path.clone())));
    assert_eq!(
        cp.get_class("com.acme.Greeter").unwrap().super_class.as_deref(),
        Some("java.lang.Object")
    );

    cp.remove_jar(&jar_path);
    assert!(cp.get_class("com.acme.Greeter").is_none());
    let _ = fs::remove_file(&jar_path);
}

#[test]
fn inheritance_dedup_static_private_filtering_and_jdk_hover() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let parent = ParsedClassFile {
        fqn: "com.acme.Base".into(),
        simple_name: "Base".into(),
        package: Some("com.acme".into()),
        type_params: Vec::new(),
        super_class: Some("java.lang.Object".into()),
        generic_super_class: None,
        interfaces: vec![],
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: vec![ClassFieldInfo {
            name: "secret".into(),
            type_name: "int".into(),
            generic_type: None,
            descriptor: "I".into(),
            is_public: false,
            is_protected: false,
            is_private: true,
            is_static: false,
        }],
        methods: vec![
            ClassMethodInfo {
                name: "speak".into(),
                type_params: Vec::new(),
                param_types: vec![],
                generic_param_types: Vec::new(),
                return_type: "void".into(),
                generic_return_type: None,
                descriptor: "()V".into(),
                is_public: true,
                is_protected: false,
                is_private: false,
                is_static: false,
                is_varargs: false,
            },
            ClassMethodInfo {
                name: "hidden".into(),
                type_params: Vec::new(),
                param_types: vec![],
                generic_param_types: Vec::new(),
                return_type: "void".into(),
                generic_return_type: None,
                descriptor: "()V".into(),
                is_public: false,
                is_protected: false,
                is_private: true,
                is_static: false,
                is_varargs: false,
            },
        ],
    };
    let child = ParsedClassFile {
        fqn: "com.acme.Child".into(),
        simple_name: "Child".into(),
        package: Some("com.acme".into()),
        type_params: Vec::new(),
        super_class: Some("com.acme.Base".into()),
        generic_super_class: None,
        interfaces: vec![],
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: vec![],
        methods: vec![ClassMethodInfo {
            name: "speak".into(),
            type_params: Vec::new(),
            param_types: vec![],
            generic_param_types: Vec::new(),
            return_type: "void".into(),
            generic_return_type: None,
            descriptor: "()V".into(),
            is_public: true,
            is_protected: false,
            is_private: false,
            is_static: false,
            is_varargs: false,
        }],
    };
    cp.insert_class_if_absent(parent, ClassOrigin::FallbackJdkMetadata);
    cp.insert_class_if_absent(child, ClassOrigin::FallbackJdkMetadata);

    let (fields, methods) = cp.collect_members("com.acme.Child", ReceiverKind::Instance);
    // Inherited private field/method must NOT leak
    assert!(!fields.iter().any(|f| f.name == "secret"));
    assert!(!methods.iter().any(|m| m.name == "hidden"));
    // Overridden `speak()` appears only once
    assert_eq!(methods.iter().filter(|m| m.name == "speak").count(), 1);

    // ArrayList + List + Map + Collection completion
    let (_, list_methods) = cp.collect_members("java.util.ArrayList", ReceiverKind::Instance);
    assert!(list_methods.iter().any(|m| m.name == "add"));
    assert!(list_methods.iter().any(|m| m.name == "get"));
    assert!(list_methods.iter().any(|m| m.name == "ensureCapacity"));

    // Static vs Instance filtering on System
    let (sys_static_fields, _) = cp.collect_members("java.lang.System", ReceiverKind::StaticType);
    assert!(sys_static_fields.iter().any(|f| f.name == "out"));

    // Hover metadata
    let hover = cp.hover_for_type("java.lang.String").unwrap();
    match hover.contents {
        HoverContents::Markup(m) => {
            assert!(m.value.contains("public final class java.lang.String"));
            assert!(m.value.contains("Fallback JDK metadata"));
            assert!(m.value.contains("CharSequence"));
        }
        _ => panic!("expected markdown"),
    }
}

#[test]
fn project_source_completion_utf8_safety_and_precedence() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    // 1. Project source `com.pets.Dog`
    let dog_uri = Url::parse("file:///Dog.java").unwrap();
    let dog_src = "package com.pets;\npublic class Dog {\n    public String breed;\n    public void bark() {}\n}\n";
    let dog_t = parse_java(dog_src, None).unwrap();
    let dog_li = LineIndex::new(dog_src);
    let dog_m = Arc::new(build_file_symbol_model(&dog_t, dog_src, &dog_li));
    let dog_id = vfs.set_open_buffer(&dog_uri, Arc::from(dog_src));
    sym_idx.update_file(dog_id, dog_uri, dog_m);

    // 2. Deliberately insert a DIFFERENT binary `com.pets.Dog` in ClasspathIndex
    let binary_dog = ParsedClassFile {
        fqn: "com.pets.Dog".into(),
        simple_name: "Dog".into(),
        package: Some("com.pets".into()),
        type_params: Vec::new(),
        super_class: Some("java.lang.Object".into()),
        generic_super_class: None,
        interfaces: vec![],
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: vec![ClassFieldInfo {
            name: "binaryTag".into(),
            type_name: "int".into(),
            generic_type: None,
            descriptor: "I".into(),
            is_public: true,
            is_protected: false,
            is_private: false,
            is_static: false,
        }],
        methods: vec![ClassMethodInfo {
            name: "binaryOnlyMethod".into(),
            type_params: Vec::new(),
            param_types: vec![],
            generic_param_types: Vec::new(),
            return_type: "void".into(),
            generic_return_type: None,
            descriptor: "()V".into(),
            is_public: true,
            is_protected: false,
            is_private: false,
            is_static: false,
            is_varargs: false,
        }],
    };
    assert!(cp.insert_class_if_absent(binary_dog, ClassOrigin::FallbackJdkMetadata));

    let app_src = "\
package app;
import com.pets.Dog;
import java.util.List;
import java.util.ArrayList;
import java.util.Map;
public class Main {
    public void test1() { String s = \"🚀नमस्ते\"; s. }
    public void test2() { Dog d; d. }
    public void test3() { unknownVar. }
    public void test4() { List<String> list; list. }
    public void test5() { ArrayList<String> arr; arr. }
    public void test6() { Map<String, String> map; map. }
    public void test7() { String s = \"hi\"; s.trim(). }
}
";
    let t = parse_java(app_src, None).unwrap();
    let li = LineIndex::new(app_src);
    let m = build_file_symbol_model(&t, app_src, &li);

    // UTF-8 emoji/Hindi before `s.` must not panic
    let col_s = app_src.lines().nth(6).unwrap().trim_end_matches('}').trim_end().encode_utf16().count() as u32;
    let s_items = context_completions(Some(&t), app_src, &li, &m, &sym_idx, &cp, Position::new(6, col_s));
    assert!(s_items.iter().any(|i| i.label == "substring"));

    // Source-over-binary precedence: `d.` gets source `breed`/`bark` and NOT binary-only members
    let col_d = app_src.lines().nth(7).unwrap().trim_end_matches('}').trim_end().encode_utf16().count() as u32;
    let d_items = context_completions(Some(&t), app_src, &li, &m, &sym_idx, &cp, Position::new(7, col_d));
    assert!(d_items.iter().any(|i| i.label == "breed"));
    assert!(d_items.iter().any(|i| i.label == "bark"));
    assert!(!d_items.iter().any(|i| i.label == "binaryTag"));
    assert!(!d_items.iter().any(|i| i.label == "binaryOnlyMethod"));

    // Unrelated/unknown receiver falls back safely without bogus members
    let col_unk = app_src.lines().nth(8).unwrap().trim_end_matches('}').trim_end().encode_utf16().count() as u32;
    let unk_items = context_completions(Some(&t), app_src, &li, &m, &sym_idx, &cp, Position::new(8, col_unk));
    assert!(!unk_items.iter().any(|i| i.label == "bark"));

    // Real context_completions for List, ArrayList, Map
    let col_list = app_src.lines().nth(9).unwrap().trim_end_matches('}').trim_end().encode_utf16().count() as u32;
    let list_items = context_completions(Some(&t), app_src, &li, &m, &sym_idx, &cp, Position::new(9, col_list));
    assert!(list_items.iter().any(|i| i.label == "get"));
    assert!(list_items.iter().any(|i| i.label == "size"));

    let col_arr = app_src.lines().nth(10).unwrap().trim_end_matches('}').trim_end().encode_utf16().count() as u32;
    let arr_items = context_completions(Some(&t), app_src, &li, &m, &sym_idx, &cp, Position::new(10, col_arr));
    assert!(arr_items.iter().any(|i| i.label == "ensureCapacity"));
    assert!(arr_items.iter().any(|i| i.label == "add"));

    let col_map = app_src.lines().nth(11).unwrap().trim_end_matches('}').trim_end().encode_utf16().count() as u32;
    let map_items = context_completions(Some(&t), app_src, &li, &m, &sym_idx, &cp, Position::new(11, col_map));
    assert!(map_items.iter().any(|i| i.label == "put"));
    assert!(map_items.iter().any(|i| i.label == "containsKey"));

    // Chained call `s.trim().` must not panic or return bogus members
    let col_chain = app_src.lines().nth(12).unwrap().trim_end_matches('}').trim_end().encode_utf16().count() as u32;
    let chain_items = context_completions(Some(&t), app_src, &li, &m, &sym_idx, &cp, Position::new(12, col_chain));
    assert!(!chain_items.iter().any(|i| i.label == "bark"));
}

#[test]
fn project_source_inheritance_and_visibility_filtering() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    let base_uri = Url::parse("file:///BaseAnimal.java").unwrap();
    let base_src = "\
package com.pets;
public class BaseAnimal {
    public String species;
    private int secretTag;
    public static void staticHelper() {}
    protected void breathe() {}
    private void secretPulse() {}
    public void speak() {}
}
";
    let base_t = parse_java(base_src, None).unwrap();
    let base_li = LineIndex::new(base_src);
    let base_m = Arc::new(build_file_symbol_model(&base_t, base_src, &base_li));
    let base_id = vfs.set_open_buffer(&base_uri, Arc::from(base_src));
    sym_idx.update_file(base_id, base_uri, base_m);

    let dog_uri = Url::parse("file:///SubDog.java").unwrap();
    let dog_src = "\
package com.pets;
public class SubDog extends BaseAnimal {
    public String breed;
    public static void create() {}
    @Override
    public void speak() {}
}
";
    let dog_t = parse_java(dog_src, None).unwrap();
    let dog_li = LineIndex::new(dog_src);
    let dog_m = Arc::new(build_file_symbol_model(&dog_t, dog_src, &dog_li));
    let dog_id = vfs.set_open_buffer(&dog_uri, Arc::from(dog_src));
    sym_idx.update_file(dog_id, dog_uri, dog_m);

    let app_src = "\
package app;
import com.pets.SubDog;
public class Runner {
    public void go() {
        SubDog d;
        d.
        SubDog.
    }
}
";
    let app_t = parse_java(app_src, None).unwrap();
    let app_li = LineIndex::new(app_src);
    let app_m = build_file_symbol_model(&app_t, app_src, &app_li);

    // Instance completion `d.`
    let inst = context_completions(Some(&app_t), app_src, &app_li, &app_m, &sym_idx, &cp, Position::new(5, 10));
    assert!(inst.iter().any(|i| i.label == "breed"));
    assert!(inst.iter().any(|i| i.label == "species"));
    assert!(inst.iter().any(|i| i.label == "breathe"));
    assert_eq!(inst.iter().filter(|i| i.label == "speak").count(), 1);
    assert!(!inst.iter().any(|i| i.label == "secretTag"));
    assert!(!inst.iter().any(|i| i.label == "secretPulse"));
    assert!(!inst.iter().any(|i| i.label == "staticHelper"));
    assert!(!inst.iter().any(|i| i.label == "create"));

    // Static type completion `SubDog.`
    let stat = context_completions(Some(&app_t), app_src, &app_li, &app_m, &sym_idx, &cp, Position::new(6, 15));
    assert!(stat.iter().any(|i| i.label == "create"));
    assert!(stat.iter().any(|i| i.label == "staticHelper"));
    assert!(!stat.iter().any(|i| i.label == "breed"));
}

#[test]
fn windows_jar_path_normalization_and_deleted_jar_removal() {
    use std::path::Path;

    // Cross-platform Windows extended-length, separator, drive-letter, and lexical normalization
    assert_eq!(
        normalize_jar_identity(Path::new(r"\\?\C:\Users\Dev\libs\demo.jar")),
        normalize_jar_identity(Path::new(r"c:/Users/Dev/./libs/../libs/demo.jar"))
    );
    assert_eq!(
        normalize_jar_identity(Path::new(r"\\?\UNC\Server\Share\libs\demo.jar")),
        normalize_jar_identity(Path::new(r"//server/share/libs/demo.jar"))
    );

    let cp = ClasspathIndex::new_with_fallback_jdk();
    let win_cls = ParsedClassFile {
        fqn: "com.win.LibClass".into(),
        simple_name: "LibClass".into(),
        package: Some("com.win".into()),
        type_params: Vec::new(),
        super_class: Some("java.lang.Object".into()),
        generic_super_class: None,
        interfaces: vec![],
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: vec![],
        methods: vec![],
    };
    // Stored as canonicalized Windows extended-length path, removed via watcher-style path
    assert!(cp.insert_class_if_absent(
        win_cls,
        ClassOrigin::Jar(std::path::PathBuf::from(r"\\?\C:\Workspace\libs\win.jar"))
    ));
    assert!(cp.get_class("com.win.LibClass").is_some());
    cp.remove_jar(Path::new(r"c:/Workspace/libs/win.jar"));
    assert!(cp.get_class("com.win.LibClass").is_none());

    // Real JAR on disk: index, delete from disk, then remove_jar with non-existent path
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let jar_path = std::env::temp_dir().join(format!("kynora_del_{nanos}.jar"));
    let raw = build_class_bytes_with_options("com/del/TempJar", "java/lang/Object", None, false);
    {
        let file = File::create(&jar_path).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.start_file("com/del/TempJar.class", SimpleFileOptions::default()).unwrap();
        zip.write_all(&raw).unwrap();
        zip.finish().unwrap();
    }
    assert_eq!(cp.index_jar(&jar_path), 1);
    assert!(cp.get_class("com.del.TempJar").is_some());

    // Delete file BEFORE remove_jar (simulates LSP DELETED watcher event)
    fs::remove_file(&jar_path).unwrap();
    let dot_variant = jar_path.parent().unwrap().join(".").join(jar_path.file_name().unwrap());
    cp.remove_jar(&dot_variant);
    assert!(cp.get_class("com.del.TempJar").is_none());
}

#[test]
fn jar_update_reindexes_new_classes_after_replacement() {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let jar_path = std::env::temp_dir().join(format!("kynora_upd_{nanos}.jar"));
    let raw_v1 = build_class_bytes_with_options("com/upd/V1Only", "java/lang/Object", None, false);
    let raw_v2 = build_class_bytes_with_options("com/upd/V2Only", "java/lang/Object", None, false);

    {
        let file = File::create(&jar_path).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.start_file("com/upd/V1Only.class", SimpleFileOptions::default()).unwrap();
        zip.write_all(&raw_v1).unwrap();
        zip.finish().unwrap();
    }

    let cp = ClasspathIndex::new_with_fallback_jdk();
    let jm = WorkspaceJarManager::new();
    let _ = jm.register_roots(&[std::env::temp_dir()]);
    assert_eq!(cp.index_jar(&jar_path), 1);
    assert!(cp.get_class("com.upd.V1Only").is_some());

    // Replace JAR contents on disk and process watched update
    {
        let file = File::create(&jar_path).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.start_file("com/upd/V2Only.class", SimpleFileOptions::default()).unwrap();
        zip.write_all(&raw_v2).unwrap();
        zip.finish().unwrap();
    }
    let (norm, classes) = ClasspathIndex::parse_jar_classes(&jar_path);
    jm.update_watched_jar(&norm, classes, &cp);
    assert!(cp.get_class("com.upd.V1Only").is_none());
    assert!(cp.get_class("com.upd.V2Only").is_some());
    let _ = fs::remove_file(&jar_path);
}

#[tokio::test]
async fn workspace_folder_removal_shared_jar_and_race_safety() {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let base = std::env::temp_dir().join(format!("kynora_multiroot_{nanos}"));
    let root_a = base.join("root_a");
    let root_b = base.join("root_b");
    let shared_dir = base.join("shared");
    fs::create_dir_all(&root_a).unwrap();
    fs::create_dir_all(&root_b).unwrap();
    fs::create_dir_all(&shared_dir).unwrap();

    // Ignored dir should be skipped by discover_workspace_jars
    let ignored_build = root_a.join("build");
    fs::create_dir_all(&ignored_build).unwrap();
    fs::write(ignored_build.join("ignored.jar"), b"not-a-zip").unwrap();

    let jar_a = root_a.join("a.jar");
    let jar_b = root_b.join("b.jar");
    let jar_shared = shared_dir.join("shared.jar");
    for (jp, cls_name) in [
        (&jar_a, "com/multi/OnlyA"),
        (&jar_b, "com/multi/OnlyB"),
        (&jar_shared, "com/multi/Shared"),
    ] {
        let raw = build_class_bytes_with_options(cls_name, "java/lang/Object", None, false);
        let file = File::create(jp).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.start_file(format!("{cls_name}.class"), SimpleFileOptions::default()).unwrap();
        zip.write_all(&raw).unwrap();
        zip.finish().unwrap();
    }

    let discovered = discover_workspace_jars(std::slice::from_ref(&root_a));
    assert_eq!(discovered.len(), 1);

    let cp = Arc::new(ClasspathIndex::new_with_fallback_jdk());
    let jm = Arc::new(WorkspaceJarManager::new());

    let h = spawn_jar_indexing(vec![root_a.clone(), root_b.clone()], Arc::clone(&cp), Arc::clone(&jm));
    let _ = h.wait().await;
    assert!(cp.get_class("com.multi.OnlyA").is_some());
    assert!(cp.get_class("com.multi.OnlyB").is_some());

    // Simulate shared.jar registered under both root_a and root_b
    let regs = jm.register_roots(&[root_a.clone(), root_b.clone()]);
    let (norm_s, sg) = jm.begin_jar_indexing(&jar_shared);
    let (_, shared_classes) = ClasspathIndex::parse_jar_classes(&jar_shared);
    jm.commit_jar_if_active(&regs[0].0, regs[0].1, &norm_s, sg, shared_classes.clone(), &cp);
    jm.commit_jar_if_active(&regs[1].0, regs[1].1, &norm_s, sg, shared_classes, &cp);
    let (norm_a, ag) = jm.begin_jar_indexing(&jar_a);
    let (_, a_classes) = ClasspathIndex::parse_jar_classes(&jar_a);
    jm.commit_jar_if_active(&regs[0].0, regs[0].1, &norm_a, ag, a_classes, &cp);
    let (norm_b, bg) = jm.begin_jar_indexing(&jar_b);
    let (_, b_classes) = ClasspathIndex::parse_jar_classes(&jar_b);
    jm.commit_jar_if_active(&regs[1].0, regs[1].1, &norm_b, bg, b_classes, &cp);

    // Removing root_a removes OnlyA, but keeps Shared (still owned by root_b) and OnlyB
    jm.remove_root(&root_a, &cp);
    assert!(cp.get_class("com.multi.OnlyA").is_none());
    assert!(cp.get_class("com.multi.Shared").is_some());
    assert!(cp.get_class("com.multi.OnlyB").is_some());

    // Race check: removed root_a must NOT accept late commit
    let stale_raw = build_class_bytes_with_options("com/multi/Stale", "java/lang/Object", None, false);
    let stale_cls = parse_class_bytes(&stale_raw).unwrap();
    let inserted = jm.commit_jar_if_active(&regs[0].0, regs[0].1, &norm_a, ag, vec![stale_cls], &cp);
    assert_eq!(inserted, 0);
    assert!(cp.get_class("com.multi.Stale").is_none());

    // Removing root_b cleans up Shared and OnlyB
    jm.remove_root(&root_b, &cp);
    assert!(cp.get_class("com.multi.Shared").is_none());
    assert!(cp.get_class("com.multi.OnlyB").is_none());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn concurrent_classpath_insert_remove_lookup_no_deadlock() {
    let cp = Arc::new(ClasspathIndex::new_with_fallback_jdk());
    let mut handles = Vec::new();
    for tid in 0..4usize {
        let cp_ref = Arc::clone(&cp);
        handles.push(std::thread::spawn(move || {
            let jar_path = std::path::PathBuf::from(format!("concurrent_{tid}.jar"));
            for iter in 0..25usize {
                let fqn = format!("com.conc.T{tid}_{iter}");
                let cls = ParsedClassFile {
                    fqn: fqn.clone(),
                    simple_name: format!("T{tid}_{iter}"),
                    package: Some("com.conc".into()),
                    type_params: Vec::new(),
                    super_class: Some("java.lang.Object".into()),
                    generic_super_class: None,
                    interfaces: vec![],
                    generic_interfaces: Vec::new(),
                    is_public: true,
                    is_final: false,
                    is_abstract: false,
                    is_interface: false,
                    is_enum: false,
                    fields: vec![],
                    methods: vec![],
                };
                cp_ref.insert_class_if_absent(cls, ClassOrigin::Jar(jar_path.clone()));
                let _ = cp_ref.get_class(&fqn);
                let _ = cp_ref.collect_members(&fqn, ReceiverKind::Instance);
                let _ = cp_ref.class_count();
                if iter % 5 == 0 {
                    cp_ref.remove_jar(&jar_path);
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert!(cp.get_class("java.lang.String").is_some());
}

#[test]
fn unc_forward_and_backslash_normalization_platform_independent() {
    use std::path::Path;

    let unc_fwd = normalize_jar_identity(Path::new("//server/share/repo/lib.jar"));
    let unc_bwd = normalize_jar_identity(Path::new(r"\\server\share\repo\lib.jar"));
    let unc_ext = normalize_jar_identity(Path::new(r"\\?\UNC\Server\Share\repo\lib.jar"));
    let unc_dot = normalize_jar_identity(Path::new("//SERVER/SHARE/repo/./sub/../lib.jar"));
    assert_eq!(unc_fwd, unc_bwd);
    assert_eq!(unc_fwd, unc_ext);
    assert_eq!(unc_fwd, unc_dot);

    let win_base = normalize_jar_identity(Path::new(r"C:\repo\lib.jar"));
    assert_eq!(win_base, normalize_jar_identity(Path::new(r"c:\repo\lib.jar")));
    assert_eq!(win_base, normalize_jar_identity(Path::new("C:/repo/lib.jar")));
    assert_eq!(win_base, normalize_jar_identity(Path::new(r"C:\repo\.\lib.jar")));
    assert_eq!(win_base, normalize_jar_identity(Path::new(r"C:\repo\foo\..\lib.jar")));
    assert_eq!(win_base, normalize_jar_identity(Path::new(r"\\?\C:\repo\lib.jar")));
}

#[test]
fn per_jar_generation_race_and_reregister_preservation() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let jm = WorkspaceJarManager::new();
    let root = std::path::PathBuf::from(r"C:\ws\proj");
    let jar = root.join("libs").join("foo.jar");

    let regs1 = jm.register_roots(std::slice::from_ref(&root));
    let (norm_jar, gen_v1) = jm.begin_jar_indexing(&jar);

    let v1_cls = ParsedClassFile {
        fqn: "com.race.V1Class".into(),
        simple_name: "V1Class".into(),
        package: Some("com.race".into()),
        type_params: Vec::new(),
        super_class: Some("java.lang.Object".into()),
        generic_super_class: None,
        interfaces: vec![],
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: vec![],
        methods: vec![],
    };
    let v2_cls = ParsedClassFile {
        fqn: "com.race.V2Class".into(),
        simple_name: "V2Class".into(),
        package: Some("com.race".into()),
        type_params: Vec::new(),
        super_class: Some("java.lang.Object".into()),
        generic_super_class: None,
        interfaces: vec![],
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: vec![],
        methods: vec![],
    };

    // V2 watched update happens BEFORE V1 async parse finishes
    jm.update_watched_jar(&jar, vec![v2_cls], &cp);
    assert!(cp.get_class("com.race.V2Class").is_some());

    // Late V1 commit MUST be rejected even though root is still active
    let late_v1 = jm.commit_jar_if_active(&regs1[0].0, regs1[0].1, &norm_jar, gen_v1, vec![v1_cls.clone()], &cp);
    assert_eq!(late_v1, 0);
    assert!(cp.get_class("com.race.V1Class").is_none());
    assert!(cp.get_class("com.race.V2Class").is_some());

    // Re-registering existing root MUST preserve its owned JARs
    let _regs2 = jm.register_roots(std::slice::from_ref(&root));
    assert!(jm.owned_jars_for_root(&root).contains(&norm_jar));

    // Start new watched parse, then delete JAR before parse commits -> must NOT resurrect
    let (_, gen_v3, owners_v3) = jm.begin_watched_jar_indexing(&jar).unwrap();
    jm.remove_jar(&jar, &cp);
    assert!(cp.get_class("com.race.V2Class").is_none());
    let late_watched =
        jm.commit_watched_jar_if_current(&norm_jar, gen_v3, &owners_v3, vec![v1_cls], &cp);
    assert_eq!(late_watched, 0);
    assert!(cp.get_class("com.race.V1Class").is_none());
}

#[test]
fn project_source_method_override_dedup_and_overloads() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    let base_uri = Url::parse("file:///OverrideBase.java").unwrap();
    let base_src = "\
package com.ov;
public class OverrideBase {
    public void greet(String user) {}
    public Object transform(int x) { return null; }
    public void foo(int value) {}
    public void speak() {}
}
";
    let base_t = parse_java(base_src, None).unwrap();
    let base_li = LineIndex::new(base_src);
    let base_m = Arc::new(build_file_symbol_model(&base_t, base_src, &base_li));
    let base_id = vfs.set_open_buffer(&base_uri, Arc::from(base_src));
    sym_idx.update_file(base_id, base_uri, base_m);

    let child_uri = Url::parse("file:///OverrideChild.java").unwrap();
    let child_src = "\
package com.ov;
public class OverrideChild extends OverrideBase {
    public void greet(String name) {}
    public String transform(int y) { return \"\"; }
    public void foo(String value) {}
    public void speak() {}
}
";
    let child_t = parse_java(child_src, None).unwrap();
    let child_li = LineIndex::new(child_src);
    let child_m = Arc::new(build_file_symbol_model(&child_t, child_src, &child_li));
    let child_id = vfs.set_open_buffer(&child_uri, Arc::from(child_src));
    sym_idx.update_file(child_id, child_uri, child_m);

    let app_src = "\
package app;
import com.ov.OverrideChild;
public class UseOv {
    public void run() {
        OverrideChild c;
        c.
    }
}
";
    let app_t = parse_java(app_src, None).unwrap();
    let app_li = LineIndex::new(app_src);
    let app_m = build_file_symbol_model(&app_t, app_src, &app_li);

    let items = context_completions(Some(&app_t), app_src, &app_li, &app_m, &sym_idx, &cp, Position::new(5, 10));
    assert_eq!(items.iter().filter(|i| i.label == "greet").count(), 1);
    assert_eq!(items.iter().filter(|i| i.label == "transform").count(), 1);
    assert_eq!(items.iter().filter(|i| i.label == "speak").count(), 1);
    assert_eq!(items.iter().filter(|i| i.label == "foo").count(), 2);
}

#[test]
fn project_class_extends_external_jdk_and_jar_superclass() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    // External JAR superclass
    let ext_jar_cls = ParsedClassFile {
        fqn: "com.ext.JarBase".into(),
        simple_name: "JarBase".into(),
        package: Some("com.ext".into()),
        type_params: Vec::new(),
        super_class: Some("java.lang.Object".into()),
        generic_super_class: None,
        interfaces: vec![],
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: vec![],
        methods: vec![
            ClassMethodInfo {
                name: "jarMethod".into(),
                type_params: Vec::new(),
                param_types: vec![],
                generic_param_types: Vec::new(),
                return_type: "void".into(),
                generic_return_type: None,
                descriptor: "()V".into(),
                is_public: true,
                is_protected: false,
                is_private: false,
                is_static: false,
                is_varargs: false,
            },
            ClassMethodInfo {
                name: "jarSecret".into(),
                type_params: Vec::new(),
                param_types: vec![],
                generic_param_types: Vec::new(),
                return_type: "void".into(),
                generic_return_type: None,
                descriptor: "()V".into(),
                is_public: false,
                is_protected: false,
                is_private: true,
                is_static: false,
                is_varargs: false,
            },
        ],
    };
    cp.insert_class_if_absent(ext_jar_cls, ClassOrigin::Jar(std::path::PathBuf::from("ext.jar")));

    let my_list_uri = Url::parse("file:///MyList.java").unwrap();
    let my_list_src = "\
package app;
import java.util.ArrayList;
public class MyList extends ArrayList<String> {
    public void customMethod() {}
    public int size() { return 0; }
}
";
    let ml_t = parse_java(my_list_src, None).unwrap();
    let ml_li = LineIndex::new(my_list_src);
    let ml_m = Arc::new(build_file_symbol_model(&ml_t, my_list_src, &ml_li));
    let ml_id = vfs.set_open_buffer(&my_list_uri, Arc::from(my_list_src));
    sym_idx.update_file(ml_id, my_list_uri, ml_m);

    let jar_child_uri = Url::parse("file:///JarChild.java").unwrap();
    let jar_child_src = "\
package app;
import com.ext.JarBase;
public class JarChild extends JarBase {
    public void childMethod() {}
}
";
    let jc_t = parse_java(jar_child_src, None).unwrap();
    let jc_li = LineIndex::new(jar_child_src);
    let jc_m = Arc::new(build_file_symbol_model(&jc_t, jar_child_src, &jc_li));
    let jc_id = vfs.set_open_buffer(&jar_child_uri, Arc::from(jar_child_src));
    sym_idx.update_file(jc_id, jar_child_uri, jc_m);

    let unk_uri = Url::parse("file:///UnknownChild.java").unwrap();
    let unk_src = "\
package app;
public class UnknownChild extends MissingExternalType {
    public void childOnly() {}
}
";
    let uk_t = parse_java(unk_src, None).unwrap();
    let uk_li = LineIndex::new(unk_src);
    let uk_m = Arc::new(build_file_symbol_model(&uk_t, unk_src, &uk_li));
    let uk_id = vfs.set_open_buffer(&unk_uri, Arc::from(unk_src));
    sym_idx.update_file(uk_id, unk_uri, uk_m);

    let run_case = |decl: &str| {
        let code = format!("package app;\npublic class UseExt {{\n    public void run() {{\n        {decl}\n    }}\n}}\n");
        let app_t = parse_java(&code, None).unwrap();
        let app_li = LineIndex::new(&code);
        let app_m = build_file_symbol_model(&app_t, &code, &app_li);
        let col = code.lines().nth(3).unwrap().encode_utf16().count() as u32;
        context_completions(Some(&app_t), &code, &app_li, &app_m, &sym_idx, &cp, Position::new(3, col))
    };

    let list_items = run_case("MyList list; list.");
    assert!(list_items.iter().any(|i| i.label == "customMethod"));
    assert!(list_items.iter().any(|i| i.label == "add"));
    assert!(list_items.iter().any(|i| i.label == "get"));
    assert!(list_items.iter().any(|i| i.label == "ensureCapacity"));
    assert_eq!(list_items.iter().filter(|i| i.label == "size").count(), 1);

    let jc_items = run_case("JarChild jc; jc.");
    assert!(jc_items.iter().any(|i| i.label == "childMethod"));
    assert!(jc_items.iter().any(|i| i.label == "jarMethod"));
    assert!(!jc_items.iter().any(|i| i.label == "jarSecret"));

    let uk_items = run_case("UnknownChild uc; uc.");
    assert!(uk_items.iter().any(|i| i.label == "childOnly"));
}

#[test]
fn chained_external_superclass_and_same_package_resolution() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    // Helper class in external JAR
    let helper_cls = ParsedClassFile {
        fqn: "com.example.Helper".into(),
        simple_name: "Helper".into(),
        package: Some("com.example".into()),
        type_params: Vec::new(),
        super_class: Some("java.lang.Object".into()),
        generic_super_class: None,
        interfaces: vec![],
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: vec![],
        methods: vec![
            ClassMethodInfo {
                name: "help".into(),
                type_params: Vec::new(),
                param_types: vec![],
                generic_param_types: Vec::new(),
                return_type: "void".into(),
                generic_return_type: None,
                descriptor: "()V".into(),
                is_public: true,
                is_protected: false,
                is_private: false,
                is_static: false,
                is_varargs: false,
            },
            ClassMethodInfo {
                name: "helperSecret".into(),
                type_params: Vec::new(),
                param_types: vec![],
                generic_param_types: Vec::new(),
                return_type: "void".into(),
                generic_return_type: None,
                descriptor: "()V".into(),
                is_public: false,
                is_protected: false,
                is_private: true,
                is_static: false,
                is_varargs: false,
            },
        ],
    };
    cp.insert_class_if_absent(helper_cls, ClassOrigin::Jar(std::path::PathBuf::from("ext.jar")));

    // Same-package external superclass JarBase (no explicit import needed in com.example)
    let jar_base_cls = ParsedClassFile {
        fqn: "com.example.JarBase".into(),
        simple_name: "JarBase".into(),
        package: Some("com.example".into()),
        type_params: Vec::new(),
        super_class: Some("java.lang.Object".into()),
        generic_super_class: None,
        interfaces: vec![],
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: vec![ClassFieldInfo {
            name: "extField".into(),
            type_name: "com.example.Helper".into(),
            generic_type: None,
            descriptor: "Lcom/example/Helper;".into(),
            is_public: true,
            is_protected: false,
            is_private: false,
            is_static: false,
        }],
        methods: vec![ClassMethodInfo {
            name: "extMethod".into(),
            type_params: Vec::new(),
            param_types: vec![],
            generic_param_types: Vec::new(),
            return_type: "void".into(),
            generic_return_type: None,
            descriptor: "()V".into(),
            is_public: true,
            is_protected: false,
            is_private: false,
            is_static: false,
            is_varargs: false,
        }],
    };
    cp.insert_class_if_absent(jar_base_cls, ClassOrigin::Jar(std::path::PathBuf::from("ext.jar")));

    // Ambiguous wildcard types in two unrelated packages
    for pkg in ["com.amb1", "com.amb2"] {
        cp.insert_class_if_absent(
            ParsedClassFile {
                fqn: format!("{pkg}.DupName"),
                simple_name: "DupName".into(),
                package: Some(pkg.into()),
                type_params: Vec::new(),
                super_class: Some("java.lang.Object".into()),
                generic_super_class: None,
                interfaces: vec![],
                generic_interfaces: Vec::new(),
                is_public: true,
                is_final: false,
                is_abstract: false,
                is_interface: false,
                is_enum: false,
                fields: vec![],
                methods: vec![ClassMethodInfo {
                    name: "ambMethod".into(),
                    type_params: Vec::new(),
                    param_types: vec![],
                    generic_param_types: Vec::new(),
                    return_type: "void".into(),
                    generic_return_type: None,
                    descriptor: "()V".into(),
                    is_public: true,
                    is_protected: false,
                    is_private: false,
                    is_static: false,
                    is_varargs: false,
                }],
            },
            ClassOrigin::Jar(std::path::PathBuf::from("ext.jar")),
        );
    }

    // Project class in `com.example` extending `JarBase` WITHOUT explicit import
    let child_uri = Url::parse("file:///MyChild.java").unwrap();
    let child_src = "\
package com.example;
public class MyChild extends JarBase {
    public String childField;
}
";
    let ct = parse_java(child_src, None).unwrap();
    let cli = LineIndex::new(child_src);
    let cm = Arc::new(build_file_symbol_model(&ct, child_src, &cli));
    let cid = vfs.set_open_buffer(&child_uri, Arc::from(child_src));
    sym_idx.update_file(cid, child_uri, cm);

    let app_src = "\
package com.example;
import com.amb1.*;
import com.amb2.*;
public class UseChain {
    public void run() {
        MyChild child;
        child.
        child.extField.
        DupName d;
        d.
    }
}
";
    let at = parse_java(app_src, None).unwrap();
    let ali = LineIndex::new(app_src);
    let am = build_file_symbol_model(&at, app_src, &ali);

    // 1. Direct + inherited same-package external superclass members
    let direct_items = context_completions(Some(&at), app_src, &ali, &am, &sym_idx, &cp, Position::new(6, 14));
    assert!(direct_items.iter().any(|i| i.label == "childField"));
    assert!(direct_items.iter().any(|i| i.label == "extField"));
    assert!(direct_items.iter().any(|i| i.label == "extMethod"));

    // 2. Chained completion through inherited external field `child.extField.`
    let chain_items = context_completions(Some(&at), app_src, &ali, &am, &sym_idx, &cp, Position::new(7, 23));
    assert!(chain_items.iter().any(|i| i.label == "help"));
    assert!(!chain_items.iter().any(|i| i.label == "helperSecret"));

    // 3. Ambiguous wildcard `DupName` must NOT pick an arbitrary package
    let amb_items = context_completions(Some(&at), app_src, &ali, &am, &sym_idx, &cp, Position::new(9, 10));
    assert!(!amb_items.iter().any(|i| i.label == "ambMethod"));
}

#[tokio::test]
async fn watched_jar_case_insensitive_extensions_and_non_utf8() {
    use std::path::Path;
    use tower_lsp::lsp_types::FileChangeType;

    assert!(is_jar_path(Path::new("library.jar")));
    assert!(is_jar_path(Path::new("library.JAR")));
    assert!(is_jar_path(Path::new("library.Jar")));
    assert!(is_jar_path(Path::new("library.jAr")));
    assert!(!is_jar_path(Path::new("Main.java")));

    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let bad_ext = Path::new(OsStr::from_bytes(&[b'b', b'a', b'd', b'.', 0xff, 0xfe]));
        assert!(!is_jar_path(bad_ext));
    }

    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("kynora_casejar_{nanos}"));
    fs::create_dir_all(&root).unwrap();

    let vfs = Arc::new(Vfs::new());
    let sym_idx = Arc::new(SymbolIndex::new());
    let cp = Arc::new(ClasspathIndex::new_with_fallback_jdk());
    let jm = Arc::new(WorkspaceJarManager::new());
    let _ = jm.register_roots(std::slice::from_ref(&root));

    for (idx, fname) in ["library.JAR", "library.Jar", "library.jAr"].iter().enumerate() {
        let jp = root.join(fname);
        let cls_internal = format!("com/casejar/Mod{idx}");
        let cls_fqn = format!("com.casejar.Mod{idx}");
        let raw_v1 = build_class_bytes_with_options(&cls_internal, "java/lang/Object", None, false);
        {
            let f = File::create(&jp).unwrap();
            let mut z = ZipWriter::new(f);
            z.start_file(format!("{cls_internal}.class"), SimpleFileOptions::default()).unwrap();
            z.write_all(&raw_v1).unwrap();
            z.finish().unwrap();
        }
        let uri = Url::from_file_path(&jp).unwrap();
        process_watched_file_event(&uri, FileChangeType::CREATED, &vfs, &sym_idx, &cp, &jm).await;
        assert!(cp.get_class(&cls_fqn).is_some(), "expected {cls_fqn} after CREATED");
        assert_eq!(sym_idx.indexed_file_count(), 0, "JAR must not go to Java SymbolIndex");

        // CHANGED event replaces bytecode
        let raw_v2 = build_class_bytes_with_options(&cls_internal, "java/lang/Number", None, false);
        {
            let f = File::create(&jp).unwrap();
            let mut z = ZipWriter::new(f);
            z.start_file(format!("{cls_internal}.class"), SimpleFileOptions::default()).unwrap();
            z.write_all(&raw_v2).unwrap();
            z.finish().unwrap();
        }
        process_watched_file_event(&uri, FileChangeType::CHANGED, &vfs, &sym_idx, &cp, &jm).await;
        assert_eq!(
            cp.get_class(&cls_fqn).unwrap().super_class.as_deref(),
            Some("java.lang.Number")
        );

        // DELETED event removes JAR classes
        let _ = fs::remove_file(&jp);
        process_watched_file_event(&uri, FileChangeType::DELETED, &vfs, &sym_idx, &cp, &jm).await;
        assert!(cp.get_class(&cls_fqn).is_none());
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn watched_jar_orphaned_commit_rejected_across_root_lifecycle() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let jm = WorkspaceJarManager::new();

    let root_a = std::path::PathBuf::from(r"C:\ws\root_a");
    let root_b = std::path::PathBuf::from(r"C:\ws\root_b");
    let unrelated = std::path::PathBuf::from(r"C:\ws\unrelated");
    let jar_a = root_a.join("lib").join("a.jar");
    let shared_jar = std::path::PathBuf::from(r"C:\ws\shared.jar");

    let cls_a = ParsedClassFile {
        fqn: "com.orphan.OnlyA".into(),
        simple_name: "OnlyA".into(),
        package: Some("com.orphan".into()),
        type_params: Vec::new(),
        super_class: Some("java.lang.Object".into()),
        generic_super_class: None,
        interfaces: vec![],
        generic_interfaces: Vec::new(),
        is_public: true,
        is_final: false,
        is_abstract: false,
        is_interface: false,
        is_enum: false,
        fields: vec![],
        methods: vec![],
    };

    // 1. Root removed before watched JAR commit (with unrelated root still active)
    let _ = jm.register_roots(&[root_a.clone(), unrelated.clone()]);
    let (norm_a, gen_a, owners_a) = jm.begin_watched_jar_indexing(&jar_a).unwrap();
    jm.remove_root(&root_a, &cp);
    assert_eq!(
        jm.commit_watched_jar_if_current(&norm_a, gen_a, &owners_a, vec![cls_a.clone()], &cp),
        0
    );
    assert!(cp.get_class("com.orphan.OnlyA").is_none());

    // 2. Root removed AND re-added while old watched parse is pending -> old gen rejected
    let _ = jm.register_roots(std::slice::from_ref(&root_a));
    let (_, gen_old, owners_old) = jm.begin_watched_jar_indexing(&jar_a).unwrap();
    jm.remove_root(&root_a, &cp);
    let _ = jm.register_roots(std::slice::from_ref(&root_a));
    assert_eq!(
        jm.commit_watched_jar_if_current(&norm_a, gen_old, &owners_old, vec![cls_a.clone()], &cp),
        0
    );
    assert!(cp.get_class("com.orphan.OnlyA").is_none());

    // 3. Shared JAR: one owner removed, second owner still active -> commit succeeds; last owner removed -> rejected
    let regs = jm.register_roots(&[root_a.clone(), root_b.clone()]);
    let (norm_s, sg) = jm.begin_jar_indexing(&shared_jar);
    assert_eq!(
        jm.commit_jar_if_active(&regs[0].0, regs[0].1, &norm_s, sg, vec![cls_a.clone()], &cp),
        1
    );
    assert_eq!(
        jm.commit_jar_if_active(&regs[1].0, regs[1].1, &norm_s, sg, vec![], &cp),
        0
    );
    let (_, ws_gen, ws_owners) = jm.begin_watched_jar_indexing(&shared_jar).unwrap();
    jm.remove_root(&root_a, &cp);
    assert_eq!(
        jm.commit_watched_jar_if_current(&norm_s, ws_gen, &ws_owners, vec![cls_a.clone()], &cp),
        1
    );
    assert!(cp.get_class("com.orphan.OnlyA").is_some());

    // Last owner removed before pending commit -> rejected
    let (_, ws_gen2, ws_owners2) = jm.begin_watched_jar_indexing(&shared_jar).unwrap();
    jm.remove_root(&root_b, &cp);
    assert_eq!(
        jm.commit_watched_jar_if_current(&norm_s, ws_gen2, &ws_owners2, vec![cls_a], &cp),
        0
    );
    assert!(cp.get_class("com.orphan.OnlyA").is_none());
}

#[tokio::test]
async fn async_spawn_jar_indexing_deterministic_interleavings() {
    use tokio::sync::Notify;

    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let base = std::env::temp_dir().join(format!("kynora_async_gate_{nanos}"));
    let root = base.join("ws");
    fs::create_dir_all(&root).unwrap();
    let jar = root.join("app.jar");

    let raw_v1 = build_class_bytes_with_options("com/asyncrace/V1", "java/lang/Object", None, false);
    let raw_v2 = build_class_bytes_with_options("com/asyncrace/V2", "java/lang/Object", None, false);

    let write_jar = |bytes: &[u8], cls_path: &str| {
        let f = File::create(&jar).unwrap();
        let mut z = ZipWriter::new(f);
        z.start_file(cls_path, SimpleFileOptions::default()).unwrap();
        z.write_all(bytes).unwrap();
        z.finish().unwrap();
    };

    // Case 1: V2 update arrives while V1 spawn_jar_indexing is paused before commit
    write_jar(&raw_v1, "com/asyncrace/V1.class");
    let cp = Arc::new(ClasspathIndex::new_with_fallback_jdk());
    let jm = Arc::new(WorkspaceJarManager::new());
    let gate1 = JarParseGate {
        entered: Arc::new(Notify::new()),
        proceed: Arc::new(Notify::new()),
    };
    let h1 = spawn_jar_indexing_with_gate(
        vec![root.clone()],
        Arc::clone(&cp),
        Arc::clone(&jm),
        Some(gate1.clone()),
    );
    gate1.entered.notified().await;
    write_jar(&raw_v2, "com/asyncrace/V2.class");
    let (_, v2_classes) = ClasspathIndex::parse_jar_classes(&jar);
    jm.update_watched_jar(&jar, v2_classes, &cp);
    gate1.proceed.notify_one();
    assert_eq!(h1.wait().await, 0);
    assert!(cp.get_class("com.asyncrace.V1").is_none());
    assert!(cp.get_class("com.asyncrace.V2").is_some());

    // Case 2: Delete arrives while spawn_jar_indexing is paused before commit -> must NOT resurrect
    let gate2 = JarParseGate {
        entered: Arc::new(Notify::new()),
        proceed: Arc::new(Notify::new()),
    };
    let h2 = spawn_jar_indexing_with_gate(
        vec![root.clone()],
        Arc::clone(&cp),
        Arc::clone(&jm),
        Some(gate2.clone()),
    );
    gate2.entered.notified().await;
    jm.remove_jar(&jar, &cp);
    gate2.proceed.notify_one();
    assert_eq!(h2.wait().await, 0);
    assert!(cp.get_class("com.asyncrace.V2").is_none());

    // Case 3: Root removal while spawn_jar_indexing is paused before commit
    let gate3 = JarParseGate {
        entered: Arc::new(Notify::new()),
        proceed: Arc::new(Notify::new()),
    };
    let h3 = spawn_jar_indexing_with_gate(
        vec![root.clone()],
        Arc::clone(&cp),
        Arc::clone(&jm),
        Some(gate3.clone()),
    );
    gate3.entered.notified().await;
    jm.remove_root(&root, &cp);
    gate3.proceed.notify_one();
    assert_eq!(h3.wait().await, 0);
    assert!(cp.get_class("com.asyncrace.V2").is_none());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn explicit_import_shadows_same_package_external_type() {
    use kynora_java_engine::scope::ImportSpec;

    let cp = ClasspathIndex::new_with_fallback_jdk();
    for (fqn, pkg) in [("com.example.Date", "com.example"), ("java.sql.Date", "java.sql")] {
        cp.insert_class_if_absent(
            ParsedClassFile {
                fqn: fqn.into(),
                simple_name: "Date".into(),
                package: Some(pkg.into()),
                type_params: Vec::new(),
                super_class: Some("java.lang.Object".into()),
                generic_super_class: None,
                interfaces: vec![],
                generic_interfaces: Vec::new(),
                is_public: true,
                is_final: false,
                is_abstract: false,
                is_interface: false,
                is_enum: false,
                fields: vec![],
                methods: vec![],
            },
            ClassOrigin::Jar(std::path::PathBuf::from("dates.jar")),
        );
    }

    // Explicit single-type import shadows same-package type from another compilation unit
    let explicit_imports = vec![ImportSpec {
        path: "java.sql.Date".into(),
        is_static: false,
        is_wildcard: false,
    }];
    assert_eq!(
        cp.resolve_type_fqn_in_package("Date", Some("com.example"), &explicit_imports)
            .as_deref(),
        Some("java.sql.Date")
    );

    // Without explicit import, same-package type resolves
    assert_eq!(
        cp.resolve_type_fqn_in_package("Date", Some("com.example"), &[])
            .as_deref(),
        Some("com.example.Date")
    );
}

#[test]
fn cross_package_project_field_chained_completion_uses_declaring_context() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    let add_src = |uri_str: &str, code: &str| {
        let uri = Url::parse(uri_str).unwrap();
        let t = parse_java(code, None).unwrap();
        let li = LineIndex::new(code);
        let m = Arc::new(build_file_symbol_model(&t, code, &li));
        let id = vfs.set_open_buffer(&uri, Arc::from(code));
        sym_idx.update_file(id, uri, m);
    };

    add_src(
        "file:///Helper.java",
        "package com.example;\npublic class Helper {\n    public void helpSamePkg() {}\n}\n",
    );
    add_src(
        "file:///OtherHelper.java",
        "package com.other;\npublic class Helper {\n    public void wrongHelper() {}\n}\n",
    );
    add_src(
        "file:///Widget.java",
        "package com.dep;\npublic class Widget {\n    public void spin() {}\n}\n",
    );
    add_src(
        "file:///MyChildFields.java",
        "\
package com.example;
import com.dep.Widget;
public class MyChildFields {
    public Helper helper;
    public Widget widget;
    public com.dep.Widget fqnWidget;
    public MissingFieldType unknown;
}
",
    );

    // Caller in `app` imports a DIFFERENT `Helper` (`com.other.Helper`), NOT `com.example.Helper`
    let app_src = "\
package app;
import com.example.MyChildFields;
import com.other.Helper;
public class CrossCaller {
    public void run() {
        MyChildFields child;
        child.helper.
        child.widget.
        child.fqnWidget.
        child.unknown.
    }
}
";
    let at = parse_java(app_src, None).unwrap();
    let ali = LineIndex::new(app_src);
    let am = build_file_symbol_model(&at, app_src, &ali);

    let h_items = context_completions(Some(&at), app_src, &ali, &am, &sym_idx, &cp, Position::new(6, 21));
    assert!(h_items.iter().any(|i| i.label == "helpSamePkg"));
    assert!(!h_items.iter().any(|i| i.label == "wrongHelper"));

    let w_items = context_completions(Some(&at), app_src, &ali, &am, &sym_idx, &cp, Position::new(7, 21));
    assert!(w_items.iter().any(|i| i.label == "spin"));

    let fqn_items = context_completions(Some(&at), app_src, &ali, &am, &sym_idx, &cp, Position::new(8, 24));
    assert!(fqn_items.iter().any(|i| i.label == "spin"));

    let unk_items = context_completions(Some(&at), app_src, &ali, &am, &sym_idx, &cp, Position::new(9, 22));
    assert!(!unk_items.iter().any(|i| i.label == "helpSamePkg"));
    assert!(!unk_items.iter().any(|i| i.label == "spin"));
}

#[tokio::test]
async fn two_concurrent_spawn_jar_indexing_tasks_v2_before_v1() {
    use tokio::sync::Notify;

    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let base = std::env::temp_dir().join(format!("kynora_two_tasks_{nanos}"));
    let root = base.join("ws");
    fs::create_dir_all(&root).unwrap();
    let jar = root.join("app.jar");

    let raw_v1 = build_class_bytes_with_options("com/conc2/V1Only", "java/lang/Object", None, false);
    let raw_v2 = build_class_bytes_with_options("com/conc2/V2Only", "java/lang/Object", None, false);

    let write_jar = |bytes: &[u8], cls_path: &str| {
        let f = File::create(&jar).unwrap();
        let mut z = ZipWriter::new(f);
        z.start_file(cls_path, SimpleFileOptions::default()).unwrap();
        z.write_all(bytes).unwrap();
        z.finish().unwrap();
    };

    write_jar(&raw_v1, "com/conc2/V1Only.class");
    let cp = Arc::new(ClasspathIndex::new_with_fallback_jdk());
    let jm = Arc::new(WorkspaceJarManager::new());

    // 1. Start V1 indexing task and pause it before commit
    let gate_v1 = JarParseGate {
        entered: Arc::new(Notify::new()),
        proceed: Arc::new(Notify::new()),
    };
    let h1 = spawn_jar_indexing_with_gate(
        vec![root.clone()],
        Arc::clone(&cp),
        Arc::clone(&jm),
        Some(gate_v1.clone()),
    );
    gate_v1.entered.notified().await;

    // 2. Write V2 JAR and start a second concurrent spawn_jar_indexing_with_gate task
    write_jar(&raw_v2, "com/conc2/V2Only.class");
    let h2 = spawn_jar_indexing_with_gate(
        vec![root.clone()],
        Arc::clone(&cp),
        Arc::clone(&jm),
        None,
    );

    // 3. Let V2 commit BEFORE V1
    let v2_committed = h2.wait().await;

    // 4. Release V1 and verify its stale commit is rejected
    gate_v1.proceed.notify_one();
    let v1_committed = h1.wait().await;

    let _ = fs::remove_dir_all(&base);

    assert_eq!(v2_committed, 1);
    assert_eq!(v1_committed, 0);
    assert!(cp.get_class("com.conc2.V2Only").is_some());
    assert!(cp.get_class("com.conc2.V1Only").is_none());
}

#[test]
fn cross_index_explicit_import_shadows_same_package_project_type() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    // Project source: com.example.Date
    let proj_date_uri = Url::parse("file:///ProjectDate.java").unwrap();
    let proj_date_src = "package com.example;\npublic class Date {\n    public void projectDateOnly() {}\n}\n";
    let pd_t = parse_java(proj_date_src, None).unwrap();
    let pd_li = LineIndex::new(proj_date_src);
    let pd_m = Arc::new(build_file_symbol_model(&pd_t, proj_date_src, &pd_li));
    let pd_id = vfs.set_open_buffer(&proj_date_uri, Arc::from(proj_date_src));
    sym_idx.update_file(pd_id, proj_date_uri, pd_m);

    // Binary JAR: java.sql.Date
    cp.insert_class_if_absent(
        ParsedClassFile {
            fqn: "java.sql.Date".into(),
            simple_name: "Date".into(),
            package: Some("java.sql".into()),
            type_params: Vec::new(),
            super_class: Some("java.lang.Object".into()),
            generic_super_class: None,
            interfaces: vec![],
            generic_interfaces: Vec::new(),
            is_public: true,
            is_final: false,
            is_abstract: false,
            is_interface: false,
            is_enum: false,
            fields: vec![],
            methods: vec![ClassMethodInfo {
                name: "sqlDateOnly".into(),
                type_params: Vec::new(),
                param_types: vec![],
                generic_param_types: Vec::new(),
                return_type: "void".into(),
                generic_return_type: None,
                descriptor: "()V".into(),
                is_public: true,
                is_protected: false,
                is_private: false,
                is_static: false,
                is_varargs: false,
            }],
        },
        ClassOrigin::Jar(std::path::PathBuf::from("sql.jar")),
    );

    // 1. Caller in com.example WITH explicit `import java.sql.Date;`
    let caller_explicit = "\
package com.example;
import java.sql.Date;
public class UseSqlDate {
    public void run() {
        Date value;
        value.
    }
}
";
    let ce_t = parse_java(caller_explicit, None).unwrap();
    let ce_li = LineIndex::new(caller_explicit);
    let ce_m = build_file_symbol_model(&ce_t, caller_explicit, &ce_li);
    let ce_items =
        context_completions(Some(&ce_t), caller_explicit, &ce_li, &ce_m, &sym_idx, &cp, Position::new(5, 14));
    assert!(ce_items.iter().any(|i| i.label == "sqlDateOnly"));
    assert!(!ce_items.iter().any(|i| i.label == "projectDateOnly"));

    // 2. Caller in com.example WITHOUT explicit import -> resolves same-package project com.example.Date
    let caller_same_pkg = "\
package com.example;
public class UseProjDate {
    public void run() {
        Date value;
        value.
    }
}
";
    let cs_t = parse_java(caller_same_pkg, None).unwrap();
    let cs_li = LineIndex::new(caller_same_pkg);
    let cs_m = build_file_symbol_model(&cs_t, caller_same_pkg, &cs_li);
    let cs_items =
        context_completions(Some(&cs_t), caller_same_pkg, &cs_li, &cs_m, &sym_idx, &cp, Position::new(4, 14));
    assert!(cs_items.iter().any(|i| i.label == "projectDateOnly"));
    assert!(!cs_items.iter().any(|i| i.label == "sqlDateOnly"));

    // 3. Identical FQN `java.sql.Date` in BOTH SymbolIndex and ClasspathIndex -> source-over-binary wins
    let src_sql_uri = Url::parse("file:///SqlDateOverride.java").unwrap();
    let src_sql_code = "package java.sql;\npublic class Date {\n    public void sourceSqlMethod() {}\n}\n";
    let ss_t = parse_java(src_sql_code, None).unwrap();
    let ss_li = LineIndex::new(src_sql_code);
    let ss_m = Arc::new(build_file_symbol_model(&ss_t, src_sql_code, &ss_li));
    let ss_id = vfs.set_open_buffer(&src_sql_uri, Arc::from(src_sql_code));
    sym_idx.update_file(ss_id, src_sql_uri, ss_m);

    let sob_items =
        context_completions(Some(&ce_t), caller_explicit, &ce_li, &ce_m, &sym_idx, &cp, Position::new(5, 14));
    assert!(sob_items.iter().any(|i| i.label == "sourceSqlMethod"));
    assert!(!sob_items.iter().any(|i| i.label == "sqlDateOnly"));
}

#[test]
fn inherited_project_source_field_chained_completion() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    let add_src = |uri_str: &str, code: &str| {
        let uri = Url::parse(uri_str).unwrap();
        let t = parse_java(code, None).unwrap();
        let li = LineIndex::new(code);
        let m = Arc::new(build_file_symbol_model(&t, code, &li));
        let id = vfs.set_open_buffer(&uri, Arc::from(code));
        sym_idx.update_file(id, uri, m);
    };

    add_src(
        "file:///InhHelper.java",
        "package com.helpers;\npublic class Helper {\n    public void helpDistinctive() {}\n}\n",
    );
    add_src(
        "file:///InhOtherHelper.java",
        "package com.other;\npublic class Helper {\n    public void wrongHelper() {}\n}\n",
    );
    add_src(
        "file:///ParentWithField.java",
        "\
package com.parent;
import com.helpers.Helper;
public class ParentWithField {
    public Helper helper;
    private Helper secretHelper;
}
",
    );
    add_src(
        "file:///MyInhChild.java",
        "\
package com.child;
public class MyInhChild extends com.parent.ParentWithField {
}
",
    );

    // Caller in `app` imports `com.child.MyInhChild` and conflicting `com.other.Helper`
    let app_src = "\
package app;
import com.child.MyInhChild;
import com.other.Helper;
public class UseInhField {
    public void run() {
        MyInhChild child;
        child.
        child.helper.
    }
}
";
    let at = parse_java(app_src, None).unwrap();
    let ali = LineIndex::new(app_src);
    let am = build_file_symbol_model(&at, app_src, &ali);

    // Private inherited field must NOT leak on `child.`
    let direct_items = context_completions(Some(&at), app_src, &ali, &am, &sym_idx, &cp, Position::new(6, 14));
    assert!(direct_items.iter().any(|i| i.label == "helper"));
    assert!(!direct_items.iter().any(|i| i.label == "secretHelper"));

    // Chained `child.helper.` must use ParentWithField's declaring context (`com.helpers.Helper`),
    // NOT caller's `com.other.Helper`
    let chain_items = context_completions(Some(&at), app_src, &ali, &am, &sym_idx, &cp, Position::new(7, 21));
    assert!(chain_items.iter().any(|i| i.label == "helpDistinctive"));
    assert!(!chain_items.iter().any(|i| i.label == "wrongHelper"));
}
