use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::write::ZlibEncoder;
use flate2::Compression;
use tower_lsp::lsp_types::{HoverContents, Position};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

use kynora_java_engine::classpath::{ClassOrigin, ClasspathIndex};
use kynora_java_engine::completion::context_completions;
use kynora_java_engine::index::SymbolIndex;
use kynora_java_engine::jdk::{
    detect_project_java_version, discover_jdk, discover_jdk_with_status, is_jmod_path,
    parse_version_major, JdkConfig, JdkDiscoveryStatus, JdkIndex, JimageLoadError,
};
use kynora_java_engine::line_index::LineIndex;
use kynora_java_engine::parser::parse_java;
use kynora_java_engine::scope::build_file_symbol_model;

fn build_class_bytes(
    internal_name: &str,
    super_internal: &str,
    methods: &[(&str, &str, bool)],
) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes());
    b.extend_from_slice(&52u16.to_be_bytes());

    let cp_count: u16 = 5 + (methods.len() as u16) * 2;
    b.extend_from_slice(&cp_count.to_be_bytes());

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

    let mut next_idx: u16 = 5;
    let mut method_indices = Vec::new();
    for &(name, desc, is_static) in methods {
        push_utf8(&mut b, name);
        let n_idx = next_idx;
        next_idx += 1;
        push_utf8(&mut b, desc);
        let d_idx = next_idx;
        next_idx += 1;
        method_indices.push((n_idx, d_idx, is_static));
    }

    b.extend_from_slice(&0x0001u16.to_be_bytes());
    b.extend_from_slice(&2u16.to_be_bytes());
    b.extend_from_slice(&4u16.to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes());

    b.extend_from_slice(&(method_indices.len() as u16).to_be_bytes());
    for (n_idx, d_idx, is_static) in method_indices {
        let flags: u16 = if is_static { 0x0009 } else { 0x0001 };
        b.extend_from_slice(&flags.to_be_bytes());
        b.extend_from_slice(&n_idx.to_be_bytes());
        b.extend_from_slice(&d_idx.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes());
    }
    b.extend_from_slice(&0u16.to_be_bytes());
    b
}

/// Builds a `module-info.class` with a `Module` attribute containing unqualified and qualified
/// package exports.
fn build_module_info_bytes(
    module_name: &str,
    unqualified_pkgs: &[&str],
    qualified_pkgs: &[(&str, &str)],
) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes());
    b.extend_from_slice(&53u16.to_be_bytes()); // Java 9

    // CP layout:
    // #1 Utf8 "module-info"
    // #2 Class #1
    // #3 Utf8 "Module"
    // #4 Utf8 module_name
    // #5 Module #4
    // Then pairs of (Utf8 pkg, Package #utf) for unqualified + qualified, plus target module
    let mut cp_entries: Vec<Vec<u8>> = Vec::new();
    let push_utf8 = |list: &mut Vec<Vec<u8>>, s: &str| -> u16 {
        let mut e = vec![1];
        e.extend_from_slice(&(s.len() as u16).to_be_bytes());
        e.extend_from_slice(s.as_bytes());
        list.push(e);
        list.len() as u16
    };
    let push_tag_u16 = |list: &mut Vec<Vec<u8>>, tag: u8, idx: u16| -> u16 {
        let mut e = vec![tag];
        e.extend_from_slice(&idx.to_be_bytes());
        list.push(e);
        list.len() as u16
    };

    let u_self = push_utf8(&mut cp_entries, "module-info");
    let c_self = push_tag_u16(&mut cp_entries, 7, u_self);
    let u_attr = push_utf8(&mut cp_entries, "Module");
    let u_mod = push_utf8(&mut cp_entries, module_name);
    let m_mod = push_tag_u16(&mut cp_entries, 19, u_mod);

    let mut exp_records: Vec<(u16, Vec<u16>)> = Vec::new();
    for &pkg in unqualified_pkgs {
        let u_pkg = push_utf8(&mut cp_entries, pkg);
        let p_pkg = push_tag_u16(&mut cp_entries, 20, u_pkg);
        exp_records.push((p_pkg, vec![]));
    }
    for &(pkg, target_mod) in qualified_pkgs {
        let u_pkg = push_utf8(&mut cp_entries, pkg);
        let p_pkg = push_tag_u16(&mut cp_entries, 20, u_pkg);
        let u_t = push_utf8(&mut cp_entries, target_mod);
        let m_t = push_tag_u16(&mut cp_entries, 19, u_t);
        exp_records.push((p_pkg, vec![m_t]));
    }

    b.extend_from_slice(&((cp_entries.len() + 1) as u16).to_be_bytes());
    for e in cp_entries {
        b.extend_from_slice(&e);
    }

    b.extend_from_slice(&0x8000u16.to_be_bytes()); // ACC_MODULE
    b.extend_from_slice(&c_self.to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes()); // super
    b.extend_from_slice(&0u16.to_be_bytes()); // interfaces
    b.extend_from_slice(&0u16.to_be_bytes()); // fields
    b.extend_from_slice(&0u16.to_be_bytes()); // methods

    // 1 class attribute: Module
    b.extend_from_slice(&1u16.to_be_bytes());
    b.extend_from_slice(&u_attr.to_be_bytes());

    let mut mod_attr = Vec::new();
    mod_attr.extend_from_slice(&m_mod.to_be_bytes());
    mod_attr.extend_from_slice(&0u16.to_be_bytes()); // flags
    mod_attr.extend_from_slice(&0u16.to_be_bytes()); // version
    mod_attr.extend_from_slice(&0u16.to_be_bytes()); // requires_count
    mod_attr.extend_from_slice(&(exp_records.len() as u16).to_be_bytes());
    for (p_idx, targets) in exp_records {
        mod_attr.extend_from_slice(&p_idx.to_be_bytes());
        mod_attr.extend_from_slice(&0u16.to_be_bytes()); // export flags
        mod_attr.extend_from_slice(&(targets.len() as u16).to_be_bytes());
        for t in targets {
            mod_attr.extend_from_slice(&t.to_be_bytes());
        }
    }

    b.extend_from_slice(&(mod_attr.len() as u32).to_be_bytes());
    b.extend_from_slice(&mod_attr);
    b
}

#[test]
fn jdk_version_parsing_maven_gradle_and_invalid_installations() {
    assert_eq!(parse_version_major("8"), Some(8));
    assert_eq!(parse_version_major("1.8"), Some(8));
    assert_eq!(parse_version_major("1.8.0_392"), Some(8));
    assert_eq!(parse_version_major("17"), Some(17));
    assert_eq!(parse_version_major("21"), Some(21));
    assert_eq!(parse_version_major("temurin-17"), Some(17));
    assert_eq!(parse_version_major("temurin-17.0.9"), Some(17));
    assert_eq!(parse_version_major("zulu-21"), Some(21));
    assert_eq!(parse_version_major("17-ea"), Some(17));
    assert_eq!(parse_version_major("21.0.2"), Some(21));

    assert_eq!(parse_version_major(""), None);
    assert_eq!(parse_version_major("temurin"), None);
    assert_eq!(parse_version_major("abc"), None);
    assert_eq!(parse_version_major("0"), None);
    assert_eq!(parse_version_major("1"), None);
    assert_eq!(parse_version_major("1.2"), None);
    assert_eq!(parse_version_major("999"), None);
    assert_eq!(parse_version_major("17foo"), None);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("kynora_ver_{nanos}"));
    let p_pom = base.join("pom_plugin");
    let p_gr = base.join("gradle_compat");
    let p_kts = base.join("gradle_kts");
    let p_bad_jdk = base.join("not_a_jdk");
    for d in [&p_pom, &p_gr, &p_kts, &p_bad_jdk] {
        fs::create_dir_all(d).unwrap();
    }

    fs::write(
        p_pom.join("pom.xml"),
        "<project><build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><configuration><release>17</release></configuration></plugin></plugins></build></project>",
    )
    .unwrap();
    assert_eq!(detect_project_java_version(&[p_pom]), Some(17));

    fs::write(
        p_gr.join("build.gradle"),
        "sourceCompatibility = JavaVersion.VERSION_1_8\n",
    )
    .unwrap();
    assert_eq!(detect_project_java_version(&[p_gr]), Some(8));

    fs::write(
        p_kts.join("build.gradle.kts"),
        "java { toolchain { languageVersion.set(JavaLanguageVersion.of(21)) } }\n",
    )
    .unwrap();
    assert_eq!(detect_project_java_version(&[p_kts]), Some(21));

    // Invalid installation without jmods/ or lib/modules must be rejected
    assert!(kynora_java_engine::jdk::validate_jdk_home(&p_bad_jdk).is_none());
    let (bad_inst, bad_status) = discover_jdk_with_status(&JdkConfig {
        explicit_home: Some(p_bad_jdk),
        workspace_roots: vec![],
    });
    assert!(bad_inst.is_none());
    assert_eq!(bad_status, JdkDiscoveryStatus::NoJdkFound);

    // Legacy JDK 8 (`jre/lib/rt.jar`) must be explicitly rejected as unsupported
    let jdk8_dir = base.join("jdk8_legacy");
    fs::create_dir_all(jdk8_dir.join("jre").join("lib")).unwrap();
    File::create(jdk8_dir.join("jre").join("lib").join("rt.jar")).unwrap();
    let (j8_inst, j8_status) = discover_jdk_with_status(&JdkConfig {
        explicit_home: Some(jdk8_dir.clone()),
        workspace_roots: vec![],
    });
    assert!(j8_inst.is_none());
    assert_eq!(
        j8_status,
        JdkDiscoveryStatus::UnsupportedLegacyJdk8(jdk8_dir)
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn jmod_case_insensitive_module_exports_and_exact_lru_eviction() {
    assert!(is_jmod_path(Path::new("java.base.jmod")));
    assert!(is_jmod_path(Path::new("JAVA.BASE.JMOD")));
    assert!(is_jmod_path(Path::new("Java.Base.Jmod")));
    assert!(!is_jmod_path(Path::new("readme.txt")));

    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        assert!(!is_jmod_path(Path::new(OsStr::from_bytes(&[
            b'b', b'a', b'd', b'.', 0xff, 0xfe
        ]))));
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let jdk_home = std::env::temp_dir().join(format!("kynora_modexp_{nanos}"));
    let jmods_dir = jdk_home.join("jmods");
    fs::create_dir_all(&jmods_dir).unwrap();
    fs::write(jdk_home.join("release"), "JAVA_VERSION=\"21.0.4\"\n").unwrap();

    // Case-insensitive `.JMOD` filename
    let jmod_path = jmods_dir.join("Java.Base.JMOD");
    {
        let mut zip_buf = std::io::Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut zip_buf);
            let mod_info = build_module_info_bytes(
                "java.base",
                &["java/lang", "java/util"],
                &[("sun/nio/ch", "java.desktop")],
            );
            zw.start_file("classes/module-info.class", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(&mod_info).unwrap();

            for (name, bytes) in [
                (
                    "classes/java/lang/String.class",
                    build_class_bytes(
                        "java/lang/String",
                        "java/lang/Object",
                        &[("trim", "()Ljava/lang/String;", false)],
                    ),
                ),
                (
                    "classes/java/util/Scanner.class",
                    build_class_bytes(
                        "java/util/Scanner",
                        "java/lang/Object",
                        &[("nextLine", "()Ljava/lang/String;", false)],
                    ),
                ),
                (
                    "classes/java/util/HashMap.class",
                    build_class_bytes(
                        "java/util/HashMap",
                        "java/lang/Object",
                        &[(
                            "put",
                            "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
                            false,
                        )],
                    ),
                ),
                (
                    "classes/sun/nio/ch/InternalCh.class",
                    build_class_bytes("sun/nio/ch/InternalCh", "java/lang/Object", &[]),
                ),
                (
                    "classes/jdk/internal/misc/Unsafe.class",
                    build_class_bytes("jdk/internal/misc/Unsafe", "java/lang/Object", &[]),
                ),
            ] {
                zw.start_file(name, SimpleFileOptions::default()).unwrap();
                zw.write_all(&bytes).unwrap();
            }
            zw.finish().unwrap();
        }
        let mut f = File::create(&jmod_path).unwrap();
        f.write_all(b"JM\x01\x00").unwrap();
        f.write_all(&zip_buf.into_inner()).unwrap();
    }

    let inst = discover_jdk(&JdkConfig {
        explicit_home: Some(jdk_home.clone()),
        workspace_roots: vec![],
    })
    .unwrap();

    // Capacity 0 disables caching
    let jdk_cap0 = JdkIndex::from_installation_with_capacity(inst.clone(), 0);
    assert!(jdk_cap0.get_or_load_class("java.util.Scanner").is_some());
    assert_eq!(jdk_cap0.cache_len(), 0);

    // Exported packages visible; qualified (`sun.nio.ch`) and non-exported (`jdk.internal.misc`) hidden
    let jdk = Arc::new(JdkIndex::from_installation_with_capacity(inst, 2));
    assert!(jdk.contains_class("java.lang.String"));
    assert!(jdk.contains_class("java.util.Scanner"));
    assert!(jdk.contains_class("java.util.HashMap"));
    assert!(!jdk.contains_class("sun.nio.ch.InternalCh"));
    assert!(!jdk.contains_class("jdk.internal.misc.Unsafe"));
    assert_eq!(jdk.jimage_diagnostics.filtered_non_exported, 2);
    assert_eq!(jdk.cache_len(), 0);

    // Exact LRU eviction test with capacity = 2:
    // 1. Load A (String) -> [String]
    // 2. Load B (Scanner) -> [String, Scanner]
    // 3. Access A (String) -> [Scanner, String]
    // 4. Load C (HashMap) -> evicts Scanner -> [String, HashMap]
    assert!(jdk.get_or_load_class("java.lang.String").is_some());
    assert!(jdk.get_or_load_class("java.util.Scanner").is_some());
    assert_eq!(jdk.cache_len(), 2);
    assert!(jdk.get_or_load_class("java.lang.String").is_some());
    assert!(jdk.get_or_load_class("java.util.HashMap").is_some());
    assert_eq!(jdk.cache_len(), 2);
    // Evicted Scanner can still be reloaded cleanly
    assert!(jdk.get_or_load_class("java.util.Scanner").is_some());
    assert_eq!(jdk.cache_len(), 2);

    // Concurrent lookups & eviction
    let mut handles = Vec::new();
    for _ in 0..4 {
        let jref = Arc::clone(&jdk);
        handles.push(std::thread::spawn(move || {
            for fqn in ["java.lang.String", "java.util.Scanner", "java.util.HashMap"] {
                assert!(jref.get_or_load_class(fqn).is_some());
                assert!(jref.cache_len() <= 2);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Hover & completion on ClasspathIndex respect module exports
    let cp = ClasspathIndex::new_with_fallback_jdk();
    cp.attach_jdk(jdk);
    assert!(cp.hover_for_type("jdk.internal.misc.Unsafe").is_none());
    assert!(cp.hover_for_type("sun.nio.ch.InternalCh").is_none());
    match cp.hover_for_type("java.util.Scanner").unwrap().contents {
        HoverContents::Markup(m) => assert!(m.value.contains("JDK module:")),
        _ => panic!("expected markdown"),
    }

    let _ = fs::remove_dir_all(&jdk_home);
}

#[test]
fn jimage_29_byte_cafefafa_zip_compact_cp_and_malformed_bounds() {
    use kynora_java_engine::jdk::{JIMAGE_COMPRESSED_HEADER_MAGIC, JIMAGE_COMPRESSED_HEADER_SIZE};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let jdk_home = std::env::temp_dir().join(format!("kynora_jimg29_{nanos}"));
    let lib_dir = jdk_home.join("lib");
    fs::create_dir_all(&lib_dir).unwrap();

    let scan_bytes = build_class_bytes(
        "java/util/Scanner",
        "java/lang/Object",
        &[("nextLine", "()Ljava/lang/String;", false)],
    );
    let map_bytes = build_class_bytes(
        "java/util/HashMap",
        "java/lang/Object",
        &[(
            "put",
            "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
            false,
        )],
    );

    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&map_bytes).unwrap();
    let compressed_payload = enc.finish().unwrap();

    let mut strings = Vec::new();
    let off_mod = 0u64;
    strings.extend_from_slice(b"java.base\0");
    let off_parent = strings.len() as u64;
    strings.extend_from_slice(b"java/util\0");
    let off_scan = strings.len() as u64;
    strings.extend_from_slice(b"Scanner\0");
    let off_map = strings.len() as u64;
    strings.extend_from_slice(b"HashMap\0");
    let off_compact = strings.len() as u64;
    strings.extend_from_slice(b"CompactCls\0");
    let off_badmagic = strings.len() as u64;
    strings.extend_from_slice(b"BadMagic\0");
    let off_trunc = strings.len() as u64;
    strings.extend_from_slice(b"TruncHdr\0");
    let off_baddecomp = strings.len() as u64;
    strings.extend_from_slice(b"BadDecomp\0");
    let off_badcontent = strings.len() as u64;
    strings.extend_from_slice(b"BadContent\0");
    let off_badcompsize = strings.len() as u64;
    strings.extend_from_slice(b"BadCompSize\0");
    let off_biguncomp = strings.len() as u64;
    strings.extend_from_slice(b"BigUncomp\0");
    let off_ext = strings.len() as u64;
    strings.extend_from_slice(b"class\0");
    let off_zip_name = strings.len() as u32;
    strings.extend_from_slice(b"zip\0");
    let off_compact_name = strings.len() as u32;
    strings.extend_from_slice(b"compact-cp\0");

    let build_hdr29 = |magic: u32,
                       comp_sz: u64,
                       uncomp_sz: u64,
                       decomp_off: u32,
                       content_off: u32,
                       term: u8,
                       be: bool| {
        let mut h = Vec::with_capacity(JIMAGE_COMPRESSED_HEADER_SIZE);
        if be {
            h.extend_from_slice(&magic.to_be_bytes());
            h.extend_from_slice(&comp_sz.to_be_bytes());
            h.extend_from_slice(&uncomp_sz.to_be_bytes());
            h.extend_from_slice(&decomp_off.to_be_bytes());
            h.extend_from_slice(&content_off.to_be_bytes());
        } else {
            h.extend_from_slice(&magic.to_le_bytes());
            h.extend_from_slice(&comp_sz.to_le_bytes());
            h.extend_from_slice(&uncomp_sz.to_le_bytes());
            h.extend_from_slice(&decomp_off.to_le_bytes());
            h.extend_from_slice(&content_off.to_le_bytes());
        }
        h.push(term);
        assert_eq!(h.len(), JIMAGE_COMPRESSED_HEADER_SIZE);
        h
    };

    // Valid 29-byte ZIP resource (BE) with contentOffset = 0xFFFF_FFFF (-1 sentinel)
    let mut zip_res = build_hdr29(
        JIMAGE_COMPRESSED_HEADER_MAGIC,
        compressed_payload.len() as u64,
        map_bytes.len() as u64,
        off_zip_name,
        u32::MAX,
        1,
        true,
    );
    zip_res.extend_from_slice(&compressed_payload);

    // Unsupported compact-cp 29-byte resource
    let mut compact_res = build_hdr29(
        JIMAGE_COMPRESSED_HEADER_MAGIC,
        4,
        16,
        off_compact_name,
        0,
        1,
        true,
    );
    compact_res.extend_from_slice(&[1, 2, 3, 4]);

    // Malformed variants
    let mut bad_magic_res = build_hdr29(0xCAFE_FEED, 4, 16, off_zip_name, 0, 1, true);
    bad_magic_res.extend_from_slice(&[1, 2, 3, 4]);
    let trunc_res = vec![0xCA, 0xFE, 0xFA, 0xFA, 0, 0]; // < 29 bytes
    let mut bad_decomp_res =
        build_hdr29(JIMAGE_COMPRESSED_HEADER_MAGIC, 4, 16, 999_999, 0, 1, true);
    bad_decomp_res.extend_from_slice(&[1, 2, 3, 4]);
    let mut bad_content_res = build_hdr29(
        JIMAGE_COMPRESSED_HEADER_MAGIC,
        4,
        16,
        off_zip_name,
        999_999,
        1,
        true,
    );
    bad_content_res.extend_from_slice(&[1, 2, 3, 4]);
    let mut bad_compsize_res = build_hdr29(
        JIMAGE_COMPRESSED_HEADER_MAGIC,
        5000,
        16,
        off_zip_name,
        0,
        1,
        true,
    );
    bad_compsize_res.extend_from_slice(&[1, 2, 3, 4]);
    let mut big_uncomp_res = build_hdr29(
        JIMAGE_COMPRESSED_HEADER_MAGIC,
        4,
        64 * 1024 * 1024,
        off_zip_name,
        0,
        1,
        true,
    );
    big_uncomp_res.extend_from_slice(&[1, 2, 3, 4]);

    let mut data_blob = Vec::new();
    let mut append_blob = |b: &[u8]| -> (u64, u64) {
        let off = data_blob.len() as u64;
        data_blob.extend_from_slice(b);
        (off, b.len() as u64)
    };

    let (o_scan, l_scan) = append_blob(&scan_bytes);
    let (o_zip, l_zip) = append_blob(&zip_res);
    let (o_comp, l_comp) = append_blob(&compact_res);
    let (o_bmag, l_bmag) = append_blob(&bad_magic_res);
    let (o_trunc, l_trunc) = append_blob(&trunc_res);
    let (o_bdec, l_bdec) = append_blob(&bad_decomp_res);
    let (o_bcnt, l_bcnt) = append_blob(&bad_content_res);
    let (o_bcsz, l_bcsz) = append_blob(&bad_compsize_res);
    let (o_bigu, l_bigu) = append_blob(&big_uncomp_res);

    let mut locs = Vec::new();
    let push_attr = |buf: &mut Vec<u8>, kind: u8, val: u64| {
        buf.push((kind << 3) | 3);
        buf.extend_from_slice(&(val as u32).to_be_bytes());
    };
    let push_entry =
        |buf: &mut Vec<u8>, base_off: u64, off: u64, comp_len: u64, uncomp_len: u64| {
            push_attr(buf, 1, off_mod);
            push_attr(buf, 2, off_parent);
            push_attr(buf, 3, base_off);
            push_attr(buf, 4, off_ext);
            push_attr(buf, 5, off);
            if comp_len > 0 {
                push_attr(buf, 6, comp_len);
            }
            push_attr(buf, 7, uncomp_len);
            buf.push(0);
        };

    push_entry(&mut locs, off_scan, o_scan, 0, l_scan);
    push_entry(&mut locs, off_map, o_zip, l_zip, map_bytes.len() as u64);
    push_entry(&mut locs, off_compact, o_comp, l_comp, 16);
    push_entry(&mut locs, off_badmagic, o_bmag, l_bmag, 16);
    push_entry(&mut locs, off_trunc, o_trunc, l_trunc, 16);
    push_entry(&mut locs, off_baddecomp, o_bdec, l_bdec, 16);
    push_entry(&mut locs, off_badcontent, o_bcnt, l_bcnt, 16);
    push_entry(&mut locs, off_badcompsize, o_bcsz, l_bcsz, 16);
    push_entry(&mut locs, off_biguncomp, o_bigu, l_bigu, 64 * 1024 * 1024);

    let modules_path = lib_dir.join("modules");
    {
        let mut f = File::create(&modules_path).unwrap();
        f.write_all(&0xCAFE_DADAu32.to_be_bytes()).unwrap();
        f.write_all(&0x0001_0000u32.to_be_bytes()).unwrap();
        f.write_all(&0u32.to_be_bytes()).unwrap();
        f.write_all(&9u32.to_be_bytes()).unwrap();
        f.write_all(&0u32.to_be_bytes()).unwrap();
        f.write_all(&(locs.len() as u32).to_be_bytes()).unwrap();
        f.write_all(&(strings.len() as u32).to_be_bytes()).unwrap();
        f.write_all(&locs).unwrap();
        f.write_all(&strings).unwrap();
        f.write_all(&data_blob).unwrap();
    }

    let inst = discover_jdk(&JdkConfig {
        explicit_home: Some(jdk_home.clone()),
        workspace_roots: vec![],
    })
    .unwrap();
    let jdk = JdkIndex::from_installation(inst);
    assert_eq!(jdk.jimage_diagnostics.uncompressed_indexed, 1);
    assert_eq!(jdk.jimage_diagnostics.compressed_zip_indexed, 1);
    assert_eq!(jdk.jimage_diagnostics.unsupported_compressed, 1);
    assert_eq!(jdk.jimage_diagnostics.malformed_entries, 6);

    let scan = jdk.try_load_class("java.util.Scanner").unwrap().unwrap();
    assert_eq!(
        scan.origin,
        ClassOrigin::Jdk {
            module: "java.base".into()
        }
    );
    let map = jdk.try_load_class("java.util.HashMap").unwrap().unwrap();
    assert!(map.class.methods.iter().any(|m| m.name == "put"));
    assert_eq!(
        jdk.try_load_class("java.util.CompactCls").err(),
        Some(JimageLoadError::UnsupportedCompression("compact-cp".into()))
    );
    assert!(!jdk.contains_class("java.util.BadMagic"));
    assert!(!jdk.contains_class("java.util.TruncHdr"));
    assert!(!jdk.contains_class("java.util.BadDecomp"));
    assert!(!jdk.contains_class("java.util.BadContent"));
    assert!(!jdk.contains_class("java.util.BadCompSize"));
    assert!(!jdk.contains_class("java.util.BigUncomp"));

    // Little-endian JImage header + 29-byte LE ZIP resource with contentOffset = 0xFFFF_FFFF
    let mut zip_res_le = build_hdr29(
        JIMAGE_COMPRESSED_HEADER_MAGIC,
        compressed_payload.len() as u64,
        map_bytes.len() as u64,
        off_zip_name,
        u32::MAX,
        1,
        false,
    );
    zip_res_le.extend_from_slice(&compressed_payload);
    let mut locs_le = Vec::new();
    push_entry(
        &mut locs_le,
        off_map,
        0,
        zip_res_le.len() as u64,
        map_bytes.len() as u64,
    );
    {
        let mut f = File::create(&modules_path).unwrap();
        f.write_all(&0xCAFE_DADAu32.to_le_bytes()).unwrap();
        f.write_all(&0x0001_0000u32.to_le_bytes()).unwrap();
        f.write_all(&0u32.to_le_bytes()).unwrap();
        f.write_all(&1u32.to_le_bytes()).unwrap();
        f.write_all(&0u32.to_le_bytes()).unwrap();
        f.write_all(&(locs_le.len() as u32).to_le_bytes()).unwrap();
        f.write_all(&(strings.len() as u32).to_le_bytes()).unwrap();
        f.write_all(&locs_le).unwrap();
        f.write_all(&strings).unwrap();
        f.write_all(&zip_res_le).unwrap();
    }
    let inst_le = discover_jdk(&JdkConfig {
        explicit_home: Some(jdk_home.clone()),
        workspace_roots: vec![],
    })
    .unwrap();
    let jdk_le = JdkIndex::from_installation(inst_le);
    assert!(jdk_le
        .try_load_class("java.util.HashMap")
        .unwrap()
        .is_some());

    let _ = fs::remove_dir_all(&jdk_home);
}

#[tokio::test]
async fn workspace_folder_jdk_reevaluation_and_stale_cache_isolation() {
    use kynora_java_engine::jdk::JdkClassLocation;
    use kynora_java_engine::workspace::{reevaluate_workspace_jdk, spawn_jdk_indexing_tracked};
    use std::collections::HashMap;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("kynora_ws_jdk_{nanos}"));
    let r17 = base.join("svc17");
    let r21 = base.join("svc21");
    let jdk_home = base.join("mock_jdk");
    fs::create_dir_all(&r17).unwrap();
    fs::create_dir_all(&r21).unwrap();
    fs::create_dir_all(jdk_home.join("jmods")).unwrap();
    fs::write(
        r17.join(".java-version"),
        "17
",
    )
    .unwrap();
    fs::write(
        r21.join(".java-version"),
        "21
",
    )
    .unwrap();
    fs::write(jdk_home.join("release"), "JAVA_VERSION=\"17.0.10\"\n").unwrap();

    // Minimal jmod
    let jmod_path = jdk_home.join("jmods").join("java.base.jmod");
    {
        let mut zb = std::io::Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut zb);
            zw.start_file(
                "classes/java/util/Scanner.class",
                SimpleFileOptions::default(),
            )
            .unwrap();
            zw.write_all(&build_class_bytes(
                "java/util/Scanner",
                "java/lang/Object",
                &[("nextLine", "()Ljava/lang/String;", false)],
            ))
            .unwrap();
            zw.finish().unwrap();
        }
        let mut f = File::create(&jmod_path).unwrap();
        f.write_all(b"JM\x01\x00").unwrap();
        f.write_all(&zb.into_inner()).unwrap();
    }

    let cp = Arc::new(ClasspathIndex::new_with_fallback_jdk());

    // 1. Startup with one root -> attaches JDK
    let h1 = reevaluate_workspace_jdk(vec![r17.clone()], Some(jdk_home.clone()), Arc::clone(&cp));
    assert!(h1.wait().await >= 1);
    assert!(cp.jdk_index().is_some());

    // 2. Add second conflicting root (without explicit_home) -> conflict detaches global JDK
    let h2 = reevaluate_workspace_jdk(vec![r17.clone(), r21], None, Arc::clone(&cp));
    assert_eq!(h2.wait().await, 0);
    assert!(cp.jdk_index().is_none());

    // 3. Remove conflicting root -> re-evaluating attaches JDK cleanly
    let h3 = reevaluate_workspace_jdk(vec![r17.clone()], Some(jdk_home.clone()), Arc::clone(&cp));
    assert!(h3.wait().await >= 1);
    assert!(cp.jdk_index().is_some());

    // 4. Stale in-flight generation must NOT overwrite newer generation
    let current = cp.current_jdk_generation();
    let stale_handle = spawn_jdk_indexing_tracked(
        JdkConfig {
            explicit_home: Some(jdk_home.clone()),
            workspace_roots: vec![r17],
        },
        Arc::clone(&cp),
        current.saturating_sub(1),
    );
    assert_eq!(stale_handle.wait().await, 0);

    // 5. Switching JdkIndex replaces old cache completely (no stale leak)
    let mut locs_a = HashMap::new();
    locs_a.insert(
        "com.jdka.OnlyA".into(),
        JdkClassLocation::Jmod {
            jmod_path: jmod_path.clone(),
            entry_name: "classes/java/util/Scanner.class".into(),
            module: "java.base".into(),
        },
    );
    let jdk_a = Arc::new(JdkIndex::from_locations_for_test(
        jdk_home.clone(),
        locs_a,
        8,
    ));
    cp.attach_jdk(jdk_a);
    assert!(cp.has_class("com.jdka.OnlyA"));

    let jdk_b = Arc::new(JdkIndex::from_locations_for_test(
        jdk_home.clone(),
        HashMap::new(),
        8,
    ));
    cp.attach_jdk(jdk_b);
    assert!(!cp.has_class("com.jdka.OnlyA"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn multi_root_conflicting_java_versions_do_not_silently_leak() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("kynora_multijdk_{nanos}"));
    let r1 = base.join("svc_java17");
    let r2 = base.join("svc_java21");
    fs::create_dir_all(&r1).unwrap();
    fs::create_dir_all(&r2).unwrap();
    fs::write(r1.join(".java-version"), "17\n").unwrap();
    fs::write(r2.join(".java-version"), "21\n").unwrap();

    let (inst_opt, status) = discover_jdk_with_status(&JdkConfig {
        explicit_home: None,
        workspace_roots: vec![r1, r2],
    });
    assert!(inst_opt.is_none());
    assert!(matches!(
        status,
        JdkDiscoveryStatus::ConflictingMultiRootVersions(ref v) if v.len() == 2
    ));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn real_jdk_host_smoke_test_if_installed() {
    let Some(inst) = discover_jdk(&JdkConfig::default()) else {
        eprintln!("SKIPPED real_jdk_host_smoke_test_if_installed: no host JDK found");
        return;
    };
    let jdk_idx = Arc::new(JdkIndex::from_installation(inst));
    assert!(jdk_idx.indexed_class_count() > 100);
    assert_eq!(jdk_idx.cache_len(), 0);

    let cp = ClasspathIndex::new_with_fallback_jdk();
    cp.attach_jdk(Arc::clone(&jdk_idx));
    let sym_idx = SymbolIndex::new();

    let run_case = |code: &str, line: u32| {
        let t = parse_java(code, None).unwrap();
        let li = LineIndex::new(code);
        let m = build_file_symbol_model(&t, code, &li);
        let col = code
            .lines()
            .nth(line as usize)
            .unwrap()
            .encode_utf16()
            .count() as u32;
        context_completions(
            Some(&t),
            code,
            &li,
            &m,
            &sym_idx,
            &cp,
            Position::new(line, col),
        )
    };

    assert!(run_case(
        "import java.util.Scanner;\nclass T { void f() {\nScanner sc;\nsc.\n}}",
        3
    )
    .iter()
    .any(|i| i.label == "nextLine"));
    assert!(run_case(
        "import java.util.HashMap;\nclass T { void f() {\nHashMap m;\nm.\n}}",
        3
    )
    .iter()
    .any(|i| i.label == "put"));
    assert!(run_case("class T { void f() {\nMath.\n}}", 1)
        .iter()
        .any(|i| i.label == "abs"));
    assert!(run_case(
        "import java.time.LocalDate;\nclass T { void f() {\nLocalDate.\n}}",
        2
    )
    .iter()
    .any(|i| i.label == "now"));
    assert!(run_case(
        "import java.nio.file.Files;\nclass T { void f() {\nFiles.\n}}",
        2
    )
    .iter()
    .any(|i| i.label == "exists"));

    assert!(cp.hover_for_type("java.util.Scanner").is_some());
}

#[test]
fn jimage_decompression_size_mismatch_truncated_corrupt_and_trailing_rejected() {
    use kynora_java_engine::jdk::{
        JdkClassLocation, JIMAGE_COMPRESSED_HEADER_MAGIC, JIMAGE_COMPRESSED_HEADER_SIZE,
    };
    use std::collections::HashMap;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("kynora_decomp_edge_{nanos}"));
    fs::create_dir_all(&base).unwrap();
    let img_path = base.join("edge.modules");

    let cls_bytes = build_class_bytes(
        "java/util/HashMap",
        "java/lang/Object",
        &[(
            "put",
            "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
            false,
        )],
    );
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&cls_bytes).unwrap();
    let valid_zip = enc.finish().unwrap();

    let mut blob = Vec::new();
    let off_valid = 0u64;
    blob.extend_from_slice(&valid_zip);

    let off_trunc = blob.len() as u64;
    let trunc_len = valid_zip.len() / 2;
    blob.extend_from_slice(&valid_zip[..trunc_len]);

    let off_bad_cksum = blob.len() as u64;
    let mut bad_cksum_zip = valid_zip.clone();
    let last_idx = bad_cksum_zip.len() - 1;
    bad_cksum_zip[last_idx] ^= 0xFF;
    blob.extend_from_slice(&bad_cksum_zip);

    let off_trail4 = blob.len() as u64;
    let mut trail4_zip = valid_zip.clone();
    trail4_zip.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    blob.extend_from_slice(&trail4_zip);

    let off_trail_small = blob.len() as u64;
    let mut trail_small_zip = valid_zip.clone();
    trail_small_zip.extend_from_slice(&[0xAA; 64]);
    blob.extend_from_slice(&trail_small_zip);

    let off_trail_large = blob.len() as u64;
    let mut trail_large_zip = valid_zip.clone();
    trail_large_zip.extend_from_slice(&vec![0xBB; 40_000]);
    blob.extend_from_slice(&trail_large_zip);

    let off_concat = blob.len() as u64;
    let mut concat_zip = valid_zip.clone();
    concat_zip.extend_from_slice(&valid_zip);
    blob.extend_from_slice(&concat_zip);

    fs::write(&img_path, &blob).unwrap();

    let mut locs = HashMap::new();
    let add_loc = |map: &mut HashMap<String, JdkClassLocation>,
                   name: &str,
                   off: u64,
                   csz: usize,
                   usz: usize| {
        map.insert(
            name.to_string(),
            JdkClassLocation::JimageCompressedZip {
                modules_path: img_path.clone(),
                offset: off,
                compressed_size: csz,
                uncompressed_size: usz,
                module: "java.base".into(),
            },
        );
    };

    add_loc(
        &mut locs,
        "edge.Valid",
        off_valid,
        valid_zip.len(),
        cls_bytes.len(),
    );
    add_loc(
        &mut locs,
        "edge.SmallerDeclared",
        off_valid,
        valid_zip.len(),
        cls_bytes.len() - 5,
    );
    add_loc(
        &mut locs,
        "edge.LargerDeclared",
        off_valid,
        valid_zip.len(),
        cls_bytes.len() + 10,
    );
    add_loc(
        &mut locs,
        "edge.Truncated",
        off_trunc,
        trunc_len,
        cls_bytes.len(),
    );
    add_loc(
        &mut locs,
        "edge.BadChecksum",
        off_bad_cksum,
        bad_cksum_zip.len(),
        cls_bytes.len(),
    );
    add_loc(
        &mut locs,
        "edge.Trail4",
        off_trail4,
        trail4_zip.len(),
        cls_bytes.len(),
    );
    add_loc(
        &mut locs,
        "edge.TrailSmall",
        off_trail_small,
        trail_small_zip.len(),
        cls_bytes.len(),
    );
    add_loc(
        &mut locs,
        "edge.TrailLarge",
        off_trail_large,
        trail_large_zip.len(),
        cls_bytes.len(),
    );
    add_loc(
        &mut locs,
        "edge.ConcatStreams",
        off_concat,
        concat_zip.len(),
        cls_bytes.len(),
    );

    let _ = (
        JIMAGE_COMPRESSED_HEADER_MAGIC,
        JIMAGE_COMPRESSED_HEADER_SIZE,
    );
    let jdk = JdkIndex::from_locations_for_test(base.clone(), locs, 8);

    // Valid resource loads and caches cleanly
    assert!(jdk.try_load_class("edge.Valid").unwrap().is_some());
    assert_eq!(jdk.cache_len(), 1);

    for bad_fqn in [
        "edge.SmallerDeclared",
        "edge.LargerDeclared",
        "edge.Truncated",
        "edge.BadChecksum",
        "edge.Trail4",
        "edge.TrailSmall",
        "edge.TrailLarge",
        "edge.ConcatStreams",
    ] {
        assert_eq!(
            jdk.try_load_class(bad_fqn).err(),
            Some(JimageLoadError::DecompressFailed),
            "expected DecompressFailed for {bad_fqn}"
        );
    }

    // Failed resources must NEVER enter cache; valid cache entry remains intact
    assert_eq!(jdk.cache_len(), 1);
    assert!(jdk.try_load_class("edge.Valid").unwrap().is_some());

    let _ = fs::remove_dir_all(&base);
}
