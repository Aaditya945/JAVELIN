use std::sync::Arc;

use tower_lsp::lsp_types::{HoverContents, Position, Url};

use kynora_java_engine::classfile::{
    parse_class_bytes, parse_class_signature, parse_field_signature, parse_method_signature,
    ClassParseError, GenericType,
};
use kynora_java_engine::classpath::{ClasspathIndex, ReceiverKind};
use kynora_java_engine::completion::context_completions;
use kynora_java_engine::index::SymbolIndex;
use kynora_java_engine::jdk::{discover_jdk, JdkConfig, JdkIndex};
use kynora_java_engine::line_index::LineIndex;
use kynora_java_engine::parser::parse_java;
use kynora_java_engine::scope::{build_file_symbol_model, parse_source_generic_type, SymbolDefKind};
use kynora_java_engine::vfs::Vfs;

#[test]
fn parses_class_signature_with_bounds_and_interfaces() {
    let sig = "<E:Ljava/lang/Object;>Ljava/util/AbstractList<TE;>;Ljava/util/List<TE;>;";
    let cs = parse_class_signature(sig).expect("valid class signature");
    assert_eq!(cs.type_params.len(), 1);
    assert_eq!(cs.type_params[0].name, "E");
    assert_eq!(cs.type_params[0].to_string(), "E");
    assert_eq!(cs.super_class.to_string(), "java.util.AbstractList<E>");
    assert_eq!(cs.interfaces.len(), 1);
    assert_eq!(cs.interfaces[0].to_string(), "java.util.List<E>");
}

#[test]
fn parses_omitted_class_bound_and_multiple_interface_bounds() {
    let sig = "<T::Ljava/lang/Comparable<TT;>;:Ljava/io/Serializable;>Ljava/lang/Object;";
    let cs = parse_class_signature(sig).expect("valid multi-bound class signature");
    assert_eq!(cs.type_params.len(), 1);
    assert_eq!(cs.type_params[0].name, "T");
    assert_eq!(cs.type_params[0].bounds.len(), 2);
    assert_eq!(
        cs.type_params[0].to_string(),
        "T extends java.lang.Comparable<T> & java.io.Serializable"
    );
    assert_eq!(
        cs.type_params[0].short_name(),
        "T extends Comparable<T> & Serializable"
    );
}

#[test]
fn parses_nested_generic_outer_inner_type() {
    let sig = "Lcom/acme/Outer<Ljava/lang/String;>.Inner<Ljava/lang/Integer;>;";
    let ty = parse_field_signature(sig).expect("valid nested generic type");
    assert_eq!(
        ty.to_string(),
        "com.acme.Outer<java.lang.String>.Inner<java.lang.Integer>"
    );
    assert_eq!(ty.short_name(), "Outer<String>.Inner<Integer>");
    match ty {
        GenericType::Class {
            fqn,
            type_args,
            outer,
        } => {
            assert_eq!(fqn, "com.acme.Outer.Inner");
            assert_eq!(type_args.len(), 1);
            assert!(outer.is_some());
        }
        other => panic!("expected Class, got {other:?}"),
    }
}

#[test]
fn parses_wildcards_arrays_and_method_signatures() {
    let f1 = parse_field_signature("Ljava/util/Map<Ljava/lang/String;+Ljava/lang/Number;>;")
        .expect("extends wildcard");
    assert_eq!(f1.short_name(), "Map<String, ? extends Number>");

    let f2 =
        parse_field_signature("Ljava/util/List<-Ljava/lang/Integer;>;").expect("super wildcard");
    assert_eq!(f2.short_name(), "List<? super Integer>");

    let f3 = parse_field_signature("Ljava/util/List<*>;").expect("unbounded wildcard");
    assert_eq!(f3.short_name(), "List<?>");

    let arr = parse_field_signature("[TE;").expect("generic array");
    assert_eq!(arr.to_string(), "E[]");

    let ms = parse_method_signature(
        "<T:Ljava/lang/Object;>(Ljava/util/List<TT;>;I)TT;^Ljava/io/IOException;^TT;",
    )
    .expect("valid method signature");
    assert_eq!(ms.type_params.len(), 1);
    assert_eq!(ms.type_params[0].name, "T");
    assert_eq!(ms.param_types.len(), 2);
    assert_eq!(ms.param_types[0].short_name(), "List<T>");
    assert_eq!(ms.param_types[1].short_name(), "int");
    assert_eq!(ms.return_type.short_name(), "T");
    assert_eq!(ms.throws_types.len(), 2);
}

#[test]
fn rejects_malformed_excessively_nested_and_invalid_identifier_signatures() {
    for bad in [
        "",
        "L;",
        "T;",
        "Ljava/util/List<>;",
        "Ljava/util/List<Ljava/lang/String;",
        "Lfoo bar;",
        "Lfoo\nbar;",
        "Lfoo\0bar;",
        "Lfoo(bar);",
        "Lfoo*bar;",
        "Lfoo+bar;",
        "Lfoo^bar;",
        "Tbad name;",
    ] {
        assert!(
            matches!(parse_field_signature(bad), Err(ClassParseError::InvalidSignature(_))),
            "expected InvalidSignature for `{bad}`"
        );
    }

    assert!(matches!(
        parse_class_signature("Ljava/lang/Object;TRAILING"),
        Err(ClassParseError::InvalidSignature(_))
    ));
    assert!(matches!(
        parse_method_signature("(I)VEXTRA"),
        Err(ClassParseError::InvalidSignature(_))
    ));

    // Valid `$` inner-class and Unicode identifiers must NOT be rejected
    let entry_sig = parse_field_signature("Ljava/util/Map$Entry<TK;TV;>;")
        .expect("valid $ inner class signature");
    assert_eq!(entry_sig.to_string(), "java.util.Map.Entry<K, V>");

    let unicode_sig = parse_field_signature("Lcom/acme/Café<Tα;>;")
        .expect("valid Unicode identifier signature");
    assert_eq!(unicode_sig.to_string(), "com.acme.Café<α>");

    // Depth limit > 64 must fail cleanly without stack overflow
    let deep_arrays = format!("{}I", "[".repeat(70));
    assert!(matches!(
        parse_field_signature(&deep_arrays),
        Err(ClassParseError::InvalidSignature(_))
    ));
}

#[test]
fn extracts_signature_attributes_from_class_binary() {
    let bytes = build_generic_box_class_bytes();
    let parsed = parse_class_bytes(&bytes).expect("parse synthetic generic class");

    assert_eq!(parsed.fqn, "com.example.Box");
    assert_eq!(parsed.type_params.len(), 1);
    assert_eq!(parsed.type_params[0].name, "T");
    assert_eq!(
        parsed.generic_super_class.as_ref().map(ToString::to_string),
        Some("java.lang.Object".to_string())
    );
    assert_eq!(parsed.generic_interfaces.len(), 1);
    assert_eq!(
        parsed.generic_interfaces[0].to_string(),
        "java.lang.Comparable<com.example.Box<T>>"
    );

    assert_eq!(parsed.fields.len(), 1);
    assert_eq!(parsed.fields[0].name, "value");
    assert_eq!(
        parsed.fields[0].generic_type,
        Some(GenericType::TypeVariable("T".to_string()))
    );

    assert_eq!(parsed.methods.len(), 1);
    assert_eq!(parsed.methods[0].name, "get");
    assert_eq!(
        parsed.methods[0].generic_return_type,
        Some(GenericType::TypeVariable("T".to_string()))
    );
}

#[test]
fn extracts_source_type_parameters_and_persists_scoped_symbol_generics() {
    let src = r#"
package demo;
import java.util.List;
import java.util.Map;
public class Repo<K extends Comparable<K>, V> {
    private List<V> items;
    public <U> List<U> echo(U input, Map<String, ? extends Number> weights) {
        return null;
    }
}
"#;
    let tree = parse_java(src, None).expect("tree");
    let li = LineIndex::new(src);
    let model = build_file_symbol_model(&tree, src, &li);

    let cls = model
        .symbols
        .iter()
        .find(|s| s.kind == SymbolDefKind::Class && s.name == "Repo")
        .expect("Repo class");
    assert_eq!(cls.type_params.len(), 2);
    assert_eq!(cls.type_params[0].name, "K");
    assert_eq!(cls.type_params[0].to_string(), "K extends Comparable<K>");
    assert_eq!(cls.type_params[1].name, "V");
    assert_eq!(cls.signature, "class Repo<K extends Comparable<K>, V>");

    let field = model
        .symbols
        .iter()
        .find(|s| s.kind == SymbolDefKind::Field && s.name == "items")
        .expect("items field");
    assert_eq!(
        field.generic_type.as_ref().map(GenericType::short_name),
        Some("List<V>".to_string())
    );

    let method = model
        .symbols
        .iter()
        .find(|s| s.kind == SymbolDefKind::Method && s.name == "echo")
        .expect("echo method");
    assert_eq!(method.type_params.len(), 1);
    assert_eq!(method.type_params[0].name, "U");
    assert_eq!(
        method.generic_type.as_ref().map(GenericType::short_name),
        Some("List<U>".to_string())
    );
    assert_eq!(method.generic_param_types.len(), 2);
    assert_eq!(method.generic_param_types[0].short_name(), "U");
    assert_eq!(
        method.generic_param_types[1].short_name(),
        "Map<String, ? extends Number>"
    );

    let param_weights = model
        .symbols
        .iter()
        .find(|s| s.kind == SymbolDefKind::Parameter && s.name == "weights")
        .expect("weights param");
    assert_eq!(
        param_weights
            .generic_type
            .as_ref()
            .map(GenericType::short_name),
        Some("Map<String, ? extends Number>".to_string())
    );

    let parsed =
        parse_source_generic_type("Map<String, ? extends Number>").expect("source generic map");
    assert_eq!(parsed.short_name(), "Map<String, ? extends Number>");
    assert_eq!(
        parse_source_generic_type("int[]"),
        Some(GenericType::Array(Box::new(GenericType::Primitive(
            "int".to_string()
        ))))
    );
    assert_eq!(parse_source_generic_type(""), None);
    assert_eq!(parse_source_generic_type("List<"), None);
    assert_eq!(parse_source_generic_type("List<>"), None);
}

#[test]
fn fallback_jdk_hover_and_completions_render_generic_signatures() {
    let idx = ClasspathIndex::new_with_fallback_jdk();
    let hover = idx.hover_for_type("java.util.ArrayList").expect("hover");
    let md = match hover.contents {
        HoverContents::Markup(m) => m.value,
        _ => panic!("expected markdown"),
    };
    assert!(md.contains("public class java.util.ArrayList<E>"), "{md}");
    assert!(md.contains("Implements: `java.util.List<E>`"), "{md}");

    let list_items = idx.completion_items_for_type("java.util.List", ReceiverKind::Instance);
    let get_item = list_items
        .iter()
        .find(|i| i.label == "get")
        .expect("List.get");
    assert_eq!(get_item.detail.as_deref(), Some("get(int) -> E"));

    let map_items = idx.completion_items_for_type("java.util.Map", ReceiverKind::Instance);
    let put_item = map_items
        .iter()
        .find(|i| i.label == "put")
        .expect("Map.put");
    assert_eq!(put_item.detail.as_deref(), Some("put(K, V) -> V"));
}

#[test]
fn project_subclass_of_generic_jdk_preserves_generic_member_details() {
    let cp = ClasspathIndex::new_with_fallback_jdk();
    let sym_idx = SymbolIndex::new();
    let vfs = Vfs::new();

    let uri = Url::parse("file:///MyList.java").unwrap();
    let src = concat!(
        "package demo;\n",
        "import java.util.ArrayList;\n",
        "public class MyList extends ArrayList<String> {\n",
        "    void test(MyList list) {\n",
        "        list.\n",
        "    }\n",
        "}\n",
    );
    let tree = parse_java(src, None).expect("tree");
    let li = LineIndex::new(src);
    let model = Arc::new(build_file_symbol_model(&tree, src, &li));
    let fid = vfs.set_open_buffer(&uri, Arc::from(src));
    sym_idx.update_file(fid, uri, Arc::clone(&model));

    // Cursor right after `list.` on line 4, col 13
    let items = context_completions(
        Some(&tree),
        src,
        &li,
        &model,
        &sym_idx,
        &cp,
        Position::new(4, 13),
    );
    let get_item = items
        .iter()
        .find(|i| i.label == "get")
        .expect("inherited get() completion");
    assert_eq!(
        get_item.detail.as_deref(),
        Some("get(int) -> E"),
        "inherited generic return type must not collapse to Object"
    );

    let add_item = items
        .iter()
        .find(|i| i.label == "add")
        .expect("inherited add() completion");
    assert_eq!(
        add_item.detail.as_deref(),
        Some("add(E) -> boolean"),
        "inherited generic param type must not collapse to Object"
    );
}

#[test]
fn real_jdk_generic_signatures_smoke_test_if_installed() {
    let Some(jdk) = discover_jdk(&JdkConfig::default()) else {
        if std::env::var_os("KYNORA_REQUIRE_HOST_JDK").is_some() {
            panic!("KYNORA_REQUIRE_HOST_JDK is set, but no host JDK 9+ was discovered");
        }
        eprintln!(
            "[SKIPPED] real_jdk_generic_signatures_smoke_test_if_installed: no host JDK 9+ found (set JAVA_HOME or install JDK 9+ to run)."
        );
        return;
    };
    let idx = ClasspathIndex::new_with_fallback_jdk();
    idx.attach_jdk(Arc::new(JdkIndex::from_installation(jdk)));

    let array_list = idx
        .get_class("java.util.ArrayList")
        .expect("ArrayList from host JDK");
    assert_eq!(
        array_list
            .type_params
            .iter()
            .map(|tp| tp.name.as_str())
            .collect::<Vec<_>>(),
        vec!["E"]
    );
    let get_m = array_list
        .methods
        .iter()
        .find(|m| m.name == "get" && m.param_types == vec!["int"])
        .expect("ArrayList.get(int)");
    assert_eq!(
        get_m.generic_return_type,
        Some(GenericType::TypeVariable("E".to_string()))
    );

    let hash_map = idx
        .get_class("java.util.HashMap")
        .expect("HashMap from host JDK");
    assert_eq!(
        hash_map
            .type_params
            .iter()
            .map(|tp| tp.name.as_str())
            .collect::<Vec<_>>(),
        vec!["K", "V"]
    );
    let put_m = hash_map
        .methods
        .iter()
        .find(|m| m.name == "put" && m.param_types.len() == 2)
        .expect("HashMap.put(K, V)");
    assert_eq!(
        put_m.generic_return_type,
        Some(GenericType::TypeVariable("V".to_string()))
    );
}

// --- Helper to build a minimal valid .class file with Signature attributes ---

fn build_generic_box_class_bytes() -> Vec<u8> {
    let mut cp: Vec<Vec<u8>> = Vec::new();
    fn add_utf8(cp: &mut Vec<Vec<u8>>, s: &str) -> u16 {
        let mut entry = vec![1u8];
        entry.extend_from_slice(&(s.len() as u16).to_be_bytes());
        entry.extend_from_slice(s.as_bytes());
        cp.push(entry);
        cp.len() as u16
    }
    fn add_class(cp: &mut Vec<Vec<u8>>, name_idx: u16) -> u16 {
        let mut entry = vec![7u8];
        entry.extend_from_slice(&name_idx.to_be_bytes());
        cp.push(entry);
        cp.len() as u16
    }

    let this_name = add_utf8(&mut cp, "com/example/Box");
    let this_cls = add_class(&mut cp, this_name);
    let super_name = add_utf8(&mut cp, "java/lang/Object");
    let super_cls = add_class(&mut cp, super_name);
    let iface_name = add_utf8(&mut cp, "java/lang/Comparable");
    let iface_cls = add_class(&mut cp, iface_name);

    let sig_attr_name = add_utf8(&mut cp, "Signature");
    let class_sig = add_utf8(
        &mut cp,
        "<T:Ljava/lang/Object;>Ljava/lang/Object;Ljava/lang/Comparable<Lcom/example/Box<TT;>;>;",
    );

    let field_name = add_utf8(&mut cp, "value");
    let field_desc = add_utf8(&mut cp, "Ljava/lang/Object;");
    let field_sig = add_utf8(&mut cp, "TT;");

    let method_name = add_utf8(&mut cp, "get");
    let method_desc = add_utf8(&mut cp, "()Ljava/lang/Object;");
    let method_sig = add_utf8(&mut cp, "()TT;");

    let mut out = Vec::new();
    out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // minor
    out.extend_from_slice(&61u16.to_be_bytes()); // major (JDK 17)
    out.extend_from_slice(&((cp.len() + 1) as u16).to_be_bytes());
    for entry in cp {
        out.extend_from_slice(&entry);
    }

    out.extend_from_slice(&0x0021u16.to_be_bytes()); // public super
    out.extend_from_slice(&this_cls.to_be_bytes());
    out.extend_from_slice(&super_cls.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // 1 interface
    out.extend_from_slice(&iface_cls.to_be_bytes());

    // 1 field
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0x0002u16.to_be_bytes()); // private
    out.extend_from_slice(&field_name.to_be_bytes());
    out.extend_from_slice(&field_desc.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // 1 attr: Signature
    out.extend_from_slice(&sig_attr_name.to_be_bytes());
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&field_sig.to_be_bytes());

    // 1 method
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0x0001u16.to_be_bytes()); // public
    out.extend_from_slice(&method_name.to_be_bytes());
    out.extend_from_slice(&method_desc.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // 1 attr: Signature
    out.extend_from_slice(&sig_attr_name.to_be_bytes());
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&method_sig.to_be_bytes());

    // 1 class attr: Signature
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&sig_attr_name.to_be_bytes());
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&class_sig.to_be_bytes());

    out
}
