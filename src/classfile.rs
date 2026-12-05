use std::collections::HashSet;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassParseError {
    InvalidMagic,
    Truncated,
    Overflow,
    InvalidConstantPoolTag(u8),
    InvalidConstantPoolIndex(u16),
    InvalidDescriptor(String),
}

impl fmt::Display for ClassParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMagic => write!(f, "invalid class file magic"),
            Self::Truncated => write!(f, "unexpected end of class file"),
            Self::Overflow => write!(f, "integer overflow while parsing class file"),
            Self::InvalidConstantPoolTag(t) => write!(f, "invalid constant pool tag {t}"),
            Self::InvalidConstantPoolIndex(i) => write!(f, "invalid constant pool index {i}"),
            Self::InvalidDescriptor(d) => write!(f, "invalid JVM descriptor `{d}`"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassFieldInfo {
    pub name: String,
    pub type_name: String,
    pub descriptor: String,
    pub is_public: bool,
    pub is_protected: bool,
    pub is_private: bool,
    pub is_static: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassMethodInfo {
    pub name: String,
    pub param_types: Vec<String>,
    pub return_type: String,
    pub descriptor: String,
    pub is_public: bool,
    pub is_protected: bool,
    pub is_private: bool,
    pub is_static: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedClassFile {
    pub fqn: String,
    pub simple_name: String,
    pub package: Option<String>,
    pub super_class: Option<String>,
    pub interfaces: Vec<String>,
    pub is_public: bool,
    pub is_final: bool,
    pub is_abstract: bool,
    pub is_interface: bool,
    pub is_enum: bool,
    pub fields: Vec<ClassFieldInfo>,
    pub methods: Vec<ClassMethodInfo>,
}

#[derive(Debug, Clone)]
enum CpEntry {
    Empty,
    Utf8(String),
    Class(u16),
    Package(u16),
    Other,
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn read_u1(&mut self) -> Result<u8, ClassParseError> {
        let b = *self.bytes.get(self.pos).ok_or(ClassParseError::Truncated)?;
        self.pos = self.pos.checked_add(1).ok_or(ClassParseError::Overflow)?;
        Ok(b)
    }

    fn read_u2(&mut self) -> Result<u16, ClassParseError> {
        let end = self.pos.checked_add(2).ok_or(ClassParseError::Overflow)?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or(ClassParseError::Truncated)?;
        self.pos = end;
        Ok(u16::from_be_bytes([slice[0], slice[1]]))
    }

    fn read_u4(&mut self) -> Result<u32, ClassParseError> {
        let end = self.pos.checked_add(4).ok_or(ClassParseError::Overflow)?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or(ClassParseError::Truncated)?;
        self.pos = end;
        Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn skip(&mut self, len: usize) -> Result<(), ClassParseError> {
        let end = self.pos.checked_add(len).ok_or(ClassParseError::Overflow)?;
        if end > self.bytes.len() {
            return Err(ClassParseError::Truncated);
        }
        self.pos = end;
        Ok(())
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], ClassParseError> {
        let end = self.pos.checked_add(len).ok_or(ClassParseError::Overflow)?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or(ClassParseError::Truncated)?;
        self.pos = end;
        Ok(slice)
    }
}

/// Converts JVM internal name (`com/acme/Outer$Inner`) to canonical Java FQN (`com.acme.Outer.Inner`).
pub fn canonicalize_internal_name(internal: &str) -> String {
    internal.replace(['/', '$'], ".")
}

/// Parses a JVM `.class` binary (`0xCAFEBABE`) in pure Rust without launching a JVM.
pub fn parse_class_bytes(bytes: &[u8]) -> Result<ParsedClassFile, ClassParseError> {
    let mut c = Cursor::new(bytes);
    if c.read_u4()? != 0xCAFE_BABE {
        return Err(ClassParseError::InvalidMagic);
    }
    let _minor = c.read_u2()?;
    let _major = c.read_u2()?;

    let cp_count = c.read_u2()? as usize;
    if cp_count == 0 {
        return Err(ClassParseError::InvalidConstantPoolIndex(0));
    }
    let mut cp = vec![CpEntry::Empty; cp_count];
    let mut idx = 1usize;
    while idx < cp_count {
        let tag = c.read_u1()?;
        match tag {
            1 => {
                let len = c.read_u2()? as usize;
                let raw = c.read_bytes(len)?;
                // Note: JVM CONSTANT_Utf8 uses Modified UTF-8 (0xC0 0x80 for NUL, CESU-8 for
                // supplementary code points). Standard ASCII/UTF-8 Java identifiers and
                // descriptors decode identically with `from_utf8_lossy`; full Modified UTF-8
                // surrogate-pair decoding is a documented M3.1 limitation.
                let s = String::from_utf8_lossy(raw).into_owned();
                cp[idx] = CpEntry::Utf8(s);
            }
            3 | 4 => {
                c.skip(4)?;
                cp[idx] = CpEntry::Other;
            }
            5 | 6 => {
                c.skip(8)?;
                cp[idx] = CpEntry::Other;
                idx += 1; // Long and Double occupy two constant-pool slots
                if idx > cp_count {
                    return Err(ClassParseError::Truncated);
                }
            }
            7 => {
                let name_idx = c.read_u2()?;
                cp[idx] = CpEntry::Class(name_idx);
            }
            8 | 16 | 19 => {
                c.skip(2)?;
                cp[idx] = CpEntry::Other;
            }
            20 => {
                let name_idx = c.read_u2()?;
                cp[idx] = CpEntry::Package(name_idx);
            }
            9 | 10 | 11 | 12 | 17 | 18 => {
                c.skip(4)?;
                cp[idx] = CpEntry::Other;
            }
            15 => {
                c.skip(3)?;
                cp[idx] = CpEntry::Other;
            }
            other => return Err(ClassParseError::InvalidConstantPoolTag(other)),
        }
        idx += 1;
    }

    let access_flags = c.read_u2()?;
    let this_class_idx = c.read_u2()?;
    let super_class_idx = c.read_u2()?;

    let fqn = resolve_cp_class(&cp, this_class_idx)?;
    let (package, simple_name) = split_fqn(&fqn);
    let super_class = if super_class_idx == 0 {
        None
    } else {
        Some(resolve_cp_class(&cp, super_class_idx)?)
    };

    let ifaces_count = c.read_u2()? as usize;
    let mut interfaces = Vec::with_capacity(ifaces_count.min(64));
    for _ in 0..ifaces_count {
        let iface_idx = c.read_u2()?;
        interfaces.push(resolve_cp_class(&cp, iface_idx)?);
    }

    let fields_count = c.read_u2()? as usize;
    let mut fields = Vec::with_capacity(fields_count.min(256));
    for _ in 0..fields_count {
        let f_flags = c.read_u2()?;
        let name_idx = c.read_u2()?;
        let desc_idx = c.read_u2()?;
        skip_attributes(&mut c)?;

        // Skip synthetic fields (0x1000)
        if f_flags & 0x1000 != 0 {
            continue;
        }
        let name = resolve_cp_utf8(&cp, name_idx)?;
        let desc = resolve_cp_utf8(&cp, desc_idx)?;
        let (ty, consumed) = parse_field_descriptor(&desc)?;
        if consumed != desc.len() {
            return Err(ClassParseError::InvalidDescriptor(desc));
        }
        fields.push(ClassFieldInfo {
            name,
            type_name: ty,
            descriptor: desc,
            is_public: f_flags & 0x0001 != 0,
            is_private: f_flags & 0x0002 != 0,
            is_protected: f_flags & 0x0004 != 0,
            is_static: f_flags & 0x0008 != 0,
        });
    }

    let methods_count = c.read_u2()? as usize;
    let mut methods = Vec::with_capacity(methods_count.min(256));
    for _ in 0..methods_count {
        let m_flags = c.read_u2()?;
        let name_idx = c.read_u2()?;
        let desc_idx = c.read_u2()?;
        skip_attributes(&mut c)?;

        // Skip synthetic/bridge methods (0x1000 | 0x0040)
        if m_flags & 0x1040 != 0 {
            continue;
        }
        let name = resolve_cp_utf8(&cp, name_idx)?;
        let desc = resolve_cp_utf8(&cp, desc_idx)?;
        if name == "<clinit>" {
            continue;
        }
        let (param_types, return_type) = parse_method_descriptor(&desc)?;
        methods.push(ClassMethodInfo {
            name,
            param_types,
            return_type,
            descriptor: desc,
            is_public: m_flags & 0x0001 != 0,
            is_private: m_flags & 0x0002 != 0,
            is_protected: m_flags & 0x0004 != 0,
            is_static: m_flags & 0x0008 != 0,
        });
    }

    Ok(ParsedClassFile {
        fqn,
        simple_name,
        package,
        super_class,
        interfaces,
        is_public: access_flags & 0x0001 != 0,
        is_final: access_flags & 0x0010 != 0,
        is_abstract: access_flags & 0x0400 != 0,
        is_interface: access_flags & 0x0200 != 0,
        is_enum: access_flags & 0x4000 != 0,
        fields,
        methods,
    })
}

fn skip_attributes(c: &mut Cursor) -> Result<(), ClassParseError> {
    let count = c.read_u2()? as usize;
    for _ in 0..count {
        let _name_idx = c.read_u2()?;
        let len = usize::try_from(c.read_u4()?).map_err(|_| ClassParseError::Overflow)?;
        c.skip(len)?;
    }
    Ok(())
}

fn resolve_cp_utf8(cp: &[CpEntry], idx: u16) -> Result<String, ClassParseError> {
    if idx == 0 {
        return Err(ClassParseError::InvalidConstantPoolIndex(idx));
    }
    match cp.get(idx as usize) {
        Some(CpEntry::Utf8(s)) => Ok(s.clone()),
        _ => Err(ClassParseError::InvalidConstantPoolIndex(idx)),
    }
}

fn resolve_cp_class(cp: &[CpEntry], idx: u16) -> Result<String, ClassParseError> {
    if idx == 0 {
        return Err(ClassParseError::InvalidConstantPoolIndex(idx));
    }
    match cp.get(idx as usize) {
        Some(CpEntry::Class(name_idx)) => {
            let raw = resolve_cp_utf8(cp, *name_idx)?;
            Ok(canonicalize_internal_name(&raw))
        }
        _ => Err(ClassParseError::InvalidConstantPoolIndex(idx)),
    }
}

fn split_fqn(fqn: &str) -> (Option<String>, String) {
    match fqn.rsplit_once('.') {
        Some((pkg, cls)) => (Some(pkg.to_string()), cls.to_string()),
        None => (None, fqn.to_string()),
    }
}

/// Strictly parses a JVM field/type descriptor (returns `Err` on invalid or truncated input).
pub fn parse_field_descriptor(desc: &str) -> Result<(String, usize), ClassParseError> {
    parse_type_descriptor(desc, false)
}

fn parse_type_descriptor(desc: &str, allow_void: bool) -> Result<(String, usize), ClassParseError> {
    let bytes = desc.as_bytes();
    if bytes.is_empty() {
        return Err(ClassParseError::InvalidDescriptor(desc.to_string()));
    }
    let mut arrays = 0usize;
    while arrays < bytes.len() && bytes[arrays] == b'[' {
        arrays += 1;
    }
    if arrays >= bytes.len() {
        return Err(ClassParseError::InvalidDescriptor(desc.to_string()));
    }

    let rest = &desc[arrays..];
    let (base, consumed) = match rest.as_bytes().first().copied() {
        Some(b'B') => ("byte".to_string(), 1),
        Some(b'C') => ("char".to_string(), 1),
        Some(b'D') => ("double".to_string(), 1),
        Some(b'F') => ("float".to_string(), 1),
        Some(b'I') => ("int".to_string(), 1),
        Some(b'J') => ("long".to_string(), 1),
        Some(b'S') => ("short".to_string(), 1),
        Some(b'Z') => ("boolean".to_string(), 1),
        Some(b'V') if allow_void && arrays == 0 => ("void".to_string(), 1),
        Some(b'L') => {
            let Some(semi) = rest.find(';') else {
                return Err(ClassParseError::InvalidDescriptor(desc.to_string()));
            };
            let raw_inner = &rest[1..semi];
            if raw_inner.is_empty() {
                return Err(ClassParseError::InvalidDescriptor(desc.to_string()));
            }
            (canonicalize_internal_name(raw_inner), semi + 1)
        }
        _ => return Err(ClassParseError::InvalidDescriptor(desc.to_string())),
    };

    let mut ty = base;
    for _ in 0..arrays {
        ty.push_str("[]");
    }
    Ok((ty, arrays + consumed))
}

/// Strictly parses a JVM method descriptor `(Params)Return` (returns `Err` on invalid input).
pub fn parse_method_descriptor(desc: &str) -> Result<(Vec<String>, String), ClassParseError> {
    if !desc.starts_with('(') {
        return Err(ClassParseError::InvalidDescriptor(desc.to_string()));
    }
    let Some(close) = desc.find(')') else {
        return Err(ClassParseError::InvalidDescriptor(desc.to_string()));
    };

    let mut params = Vec::new();
    let mut pos = 1usize;
    while pos < close {
        let (ty, consumed) = parse_type_descriptor(&desc[pos..close], false)?;
        if consumed == 0 {
            return Err(ClassParseError::InvalidDescriptor(desc.to_string()));
        }
        params.push(ty);
        pos += consumed;
    }

    let ret_slice = &desc[close + 1..];
    let (ret, ret_consumed) = parse_type_descriptor(ret_slice, true)?;
    if ret_consumed != ret_slice.len() {
        return Err(ClassParseError::InvalidDescriptor(desc.to_string()));
    }
    Ok((params, ret))
}

/// Unqualified exported packages parsed from a `module-info.class` `Module` attribute.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModuleExports {
    pub unqualified_packages: HashSet<String>,
}

/// Parses `module-info.class` and extracts unqualified exported package names (e.g. `java.util`)
/// from the JVM `Module` attribute. Qualified exports (`exports pkg to mod`) are excluded.
pub fn parse_module_exports(bytes: &[u8]) -> Result<ModuleExports, ClassParseError> {
    let mut c = Cursor::new(bytes);
    if c.read_u4()? != 0xCAFE_BABE {
        return Err(ClassParseError::InvalidMagic);
    }
    let _minor = c.read_u2()?;
    let _major = c.read_u2()?;

    let cp_count = c.read_u2()? as usize;
    if cp_count == 0 {
        return Err(ClassParseError::InvalidConstantPoolIndex(0));
    }
    let mut cp = vec![CpEntry::Empty; cp_count];
    let mut idx = 1usize;
    while idx < cp_count {
        let tag = c.read_u1()?;
        match tag {
            1 => {
                let len = c.read_u2()? as usize;
                let raw = c.read_bytes(len)?;
                let s = String::from_utf8_lossy(raw).into_owned();
                cp[idx] = CpEntry::Utf8(s);
            }
            3 | 4 => {
                c.skip(4)?;
                cp[idx] = CpEntry::Other;
            }
            5 | 6 => {
                c.skip(8)?;
                cp[idx] = CpEntry::Other;
                idx += 1;
                if idx > cp_count {
                    return Err(ClassParseError::Truncated);
                }
            }
            7 => {
                let name_idx = c.read_u2()?;
                cp[idx] = CpEntry::Class(name_idx);
            }
            8 | 16 | 19 => {
                c.skip(2)?;
                cp[idx] = CpEntry::Other;
            }
            20 => {
                let name_idx = c.read_u2()?;
                cp[idx] = CpEntry::Package(name_idx);
            }
            9 | 10 | 11 | 12 | 17 | 18 => {
                c.skip(4)?;
                cp[idx] = CpEntry::Other;
            }
            15 => {
                c.skip(3)?;
                cp[idx] = CpEntry::Other;
            }
            other => return Err(ClassParseError::InvalidConstantPoolTag(other)),
        }
        idx += 1;
    }

    let _access_flags = c.read_u2()?;
    let _this_class = c.read_u2()?;
    let _super_class = c.read_u2()?;
    let ifaces_count = c.read_u2()? as usize;
    for _ in 0..ifaces_count {
        c.skip(2)?;
    }
    let fields_count = c.read_u2()? as usize;
    for _ in 0..fields_count {
        c.skip(6)?;
        skip_attributes(&mut c)?;
    }
    let methods_count = c.read_u2()? as usize;
    for _ in 0..methods_count {
        c.skip(6)?;
        skip_attributes(&mut c)?;
    }

    let attrs_count = c.read_u2()? as usize;
    let mut exports = ModuleExports::default();
    for _ in 0..attrs_count {
        let name_idx = c.read_u2()?;
        let attr_len = c.read_u4()? as usize;
        let attr_name = resolve_cp_utf8(&cp, name_idx)?;
        if attr_name == "Module" {
            let attr_bytes = c.read_bytes(attr_len)?;
            let mut mc = Cursor::new(attr_bytes);
            let _module_name_idx = mc.read_u2()?;
            let _module_flags = mc.read_u2()?;
            let _module_version_idx = mc.read_u2()?;

            let requires_count = mc.read_u2()? as usize;
            for _ in 0..requires_count {
                mc.skip(6)?;
            }

            let exports_count = mc.read_u2()? as usize;
            for _ in 0..exports_count {
                let pkg_cp_idx = mc.read_u2()?;
                let _export_flags = mc.read_u2()?;
                let to_count = mc.read_u2()? as usize;
                for _ in 0..to_count {
                    mc.skip(2)?;
                }
                if to_count == 0 {
                    if let Some(CpEntry::Package(utf_idx)) = cp.get(pkg_cp_idx as usize) {
                        if let Ok(internal_pkg) = resolve_cp_utf8(&cp, *utf_idx) {
                            exports
                                .unqualified_packages
                                .insert(canonicalize_internal_name(&internal_pkg));
                        }
                    }
                }
            }
            return Ok(exports);
        } else {
            c.skip(attr_len)?;
        }
    }

    Ok(exports)
}
