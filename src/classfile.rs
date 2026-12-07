use std::collections::HashSet;
use std::fmt;

pub const MAX_SIGNATURE_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassParseError {
    InvalidMagic,
    Truncated,
    Overflow,
    InvalidConstantPoolTag(u8),
    InvalidConstantPoolIndex(u16),
    InvalidDescriptor(String),
    InvalidSignature(String),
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
            Self::InvalidSignature(s) => write!(f, "invalid JVM signature `{s}`"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeArgument {
    /// `*` (unbounded wildcard `?`)
    Wildcard,
    /// `+T` (`? extends T`)
    Extends(GenericType),
    /// `-T` (`? super T`)
    Super(GenericType),
    /// `T` (exact type argument)
    Exact(GenericType),
}

impl TypeArgument {
    pub fn short_name(&self) -> String {
        match self {
            Self::Wildcard => "?".to_string(),
            Self::Extends(t) => format!("? extends {}", t.short_name()),
            Self::Super(t) => format!("? super {}", t.short_name()),
            Self::Exact(t) => t.short_name(),
        }
    }
}

impl fmt::Display for TypeArgument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Wildcard => write!(f, "?"),
            Self::Extends(t) => write!(f, "? extends {t}"),
            Self::Super(t) => write!(f, "? super {t}"),
            Self::Exact(t) => write!(f, "{t}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenericType {
    /// Primitive type (`byte`, `char`, `double`, `float`, `int`, `long`, `short`, `boolean`, `void`)
    Primitive(String),
    /// Type variable (`TE;` -> `E`)
    TypeVariable(String),
    /// Array type (`[T` -> `T[]`)
    Array(Box<GenericType>),
    /// Class or interface type (`Ljava/util/List<Ljava/lang/String;>;` or `Outer<A>.Inner<B>`)
    Class {
        fqn: String,
        type_args: Vec<TypeArgument>,
        outer: Option<Box<GenericType>>,
    },
}

impl GenericType {
    pub fn short_name(&self) -> String {
        match self {
            Self::Primitive(p) | Self::TypeVariable(p) => p.clone(),
            Self::Array(inner) => format!("{}[]", inner.short_name()),
            Self::Class {
                fqn,
                type_args,
                outer,
            } => {
                let simple = fqn.rsplit('.').next().unwrap_or(fqn);
                let args = if type_args.is_empty() {
                    String::new()
                } else {
                    let rendered: Vec<String> =
                        type_args.iter().map(TypeArgument::short_name).collect();
                    format!("<{}>", rendered.join(", "))
                };
                if let Some(out) = outer {
                    format!("{}.{simple}{args}", out.short_name())
                } else {
                    format!("{simple}{args}")
                }
            }
        }
    }
}

impl fmt::Display for GenericType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Primitive(p) | Self::TypeVariable(p) => write!(f, "{p}"),
            Self::Array(inner) => write!(f, "{inner}[]"),
            Self::Class {
                fqn,
                type_args,
                outer,
            } => {
                if let Some(out) = outer {
                    let simple = fqn.rsplit('.').next().unwrap_or(fqn);
                    write!(f, "{out}.{simple}")?;
                } else {
                    write!(f, "{fqn}")?;
                }
                if !type_args.is_empty() {
                    write!(f, "<")?;
                    for (i, arg) in type_args.iter().enumerate() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "{arg}")?;
                    }
                    write!(f, ">")?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeParamDecl {
    pub name: String,
    pub bounds: Vec<GenericType>,
}

impl TypeParamDecl {
    pub fn short_name(&self) -> String {
        let non_object_bounds: Vec<String> = self
            .bounds
            .iter()
            .filter(|b| !matches!(b, GenericType::Class { fqn, type_args, .. } if fqn == "java.lang.Object" && type_args.is_empty()))
            .map(GenericType::short_name)
            .collect();
        if non_object_bounds.is_empty() {
            self.name.clone()
        } else {
            format!("{} extends {}", self.name, non_object_bounds.join(" & "))
        }
    }
}

impl fmt::Display for TypeParamDecl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let non_object_bounds: Vec<String> = self
            .bounds
            .iter()
            .filter(|b| !matches!(b, GenericType::Class { fqn, type_args, .. } if fqn == "java.lang.Object" && type_args.is_empty()))
            .map(ToString::to_string)
            .collect();
        if non_object_bounds.is_empty() {
            write!(f, "{}", self.name)
        } else {
            write!(f, "{} extends {}", self.name, non_object_bounds.join(" & "))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassSignature {
    pub type_params: Vec<TypeParamDecl>,
    pub super_class: GenericType,
    pub interfaces: Vec<GenericType>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodSignature {
    pub type_params: Vec<TypeParamDecl>,
    pub param_types: Vec<GenericType>,
    pub return_type: GenericType,
    pub throws_types: Vec<GenericType>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassFieldInfo {
    pub name: String,
    pub type_name: String,
    pub generic_type: Option<GenericType>,
    pub descriptor: String,
    pub is_public: bool,
    pub is_protected: bool,
    pub is_private: bool,
    pub is_static: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassMethodInfo {
    pub name: String,
    pub type_params: Vec<TypeParamDecl>,
    pub param_types: Vec<String>,
    pub generic_param_types: Vec<GenericType>,
    pub return_type: String,
    pub generic_return_type: Option<GenericType>,
    pub descriptor: String,
    pub is_public: bool,
    pub is_protected: bool,
    pub is_private: bool,
    pub is_static: bool,
    pub is_varargs: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedClassFile {
    pub fqn: String,
    pub simple_name: String,
    pub package: Option<String>,
    pub type_params: Vec<TypeParamDecl>,
    pub super_class: Option<String>,
    pub generic_super_class: Option<GenericType>,
    pub interfaces: Vec<String>,
    pub generic_interfaces: Vec<GenericType>,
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
        let field_sig = read_signature_attribute(&mut c, &cp)?;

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
        let generic_type = field_sig.as_deref().and_then(|s| parse_field_signature(s).ok());
        fields.push(ClassFieldInfo {
            name,
            type_name: ty,
            generic_type,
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
        let method_sig = read_signature_attribute(&mut c, &cp)?;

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
        let parsed_sig = method_sig
            .as_deref()
            .and_then(|s| parse_method_signature(s).ok());
        let (type_params, generic_param_types, generic_return_type) = match parsed_sig {
            Some(ms) => (ms.type_params, ms.param_types, Some(ms.return_type)),
            None => (Vec::new(), Vec::new(), None),
        };
        methods.push(ClassMethodInfo {
            name,
            type_params,
            param_types,
            generic_param_types,
            return_type,
            generic_return_type,
            descriptor: desc,
            is_public: m_flags & 0x0001 != 0,
            is_private: m_flags & 0x0002 != 0,
            is_protected: m_flags & 0x0004 != 0,
            is_static: m_flags & 0x0008 != 0,
            is_varargs: m_flags & 0x0080 != 0,
        });
    }

    let class_sig = read_signature_attribute(&mut c, &cp)?;
    let parsed_class_sig = class_sig
        .as_deref()
        .and_then(|s| parse_class_signature(s).ok());
    let (type_params, generic_super_class, generic_interfaces) = match parsed_class_sig {
        Some(cs) => (cs.type_params, Some(cs.super_class), cs.interfaces),
        None => (Vec::new(), None, Vec::new()),
    };

    Ok(ParsedClassFile {
        fqn,
        simple_name,
        package,
        type_params,
        super_class,
        generic_super_class,
        interfaces,
        generic_interfaces,
        is_public: access_flags & 0x0001 != 0,
        is_final: access_flags & 0x0010 != 0,
        is_abstract: access_flags & 0x0400 != 0,
        is_interface: access_flags & 0x0200 != 0,
        is_enum: access_flags & 0x4000 != 0,
        fields,
        methods,
    })
}

fn read_signature_attribute(
    c: &mut Cursor,
    cp: &[CpEntry],
) -> Result<Option<String>, ClassParseError> {
    let count = c.read_u2()? as usize;
    let mut sig = None;
    for _ in 0..count {
        let name_idx = c.read_u2()?;
        let len = usize::try_from(c.read_u4()?).map_err(|_| ClassParseError::Overflow)?;
        if sig.is_none() && len == 2 {
            if let Ok(attr_name) = resolve_cp_utf8(cp, name_idx) {
                if attr_name == "Signature" {
                    let sig_idx = c.read_u2()?;
                    if let Ok(s) = resolve_cp_utf8(cp, sig_idx) {
                        sig = Some(s);
                    }
                    continue;
                }
            }
        }
        c.skip(len)?;
    }
    Ok(sig)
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

fn parse_type_descriptor(
    desc: &str,
    allow_void: bool,
) -> Result<(String, usize), ClassParseError> {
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

/// Parses a JVMS §4.7.9.1 `ClassSignature`.
pub fn parse_class_signature(sig: &str) -> Result<ClassSignature, ClassParseError> {
    let mut p = SigParser::new(sig);
    let type_params = p.parse_type_parameters_opt()?;
    let super_class = p.parse_class_type_signature()?;
    let mut interfaces = Vec::new();
    while !p.is_eof() {
        interfaces.push(p.parse_class_type_signature()?);
    }
    Ok(ClassSignature {
        type_params,
        super_class,
        interfaces,
    })
}

/// Parses a JVMS §4.7.9.1 `FieldSignature` (`ReferenceTypeSignature`).
pub fn parse_field_signature(sig: &str) -> Result<GenericType, ClassParseError> {
    let mut p = SigParser::new(sig);
    let ty = p.parse_field_type_signature()?;
    if !p.is_eof() {
        return Err(p.err());
    }
    Ok(ty)
}

/// Parses a JVMS §4.7.9.1 `MethodSignature`.
pub fn parse_method_signature(sig: &str) -> Result<MethodSignature, ClassParseError> {
    let mut p = SigParser::new(sig);
    let type_params = p.parse_type_parameters_opt()?;
    p.expect(b'(')?;
    let mut param_types = Vec::new();
    while p.peek() != Some(b')') {
        if p.is_eof() {
            return Err(p.err());
        }
        param_types.push(p.parse_java_type_signature(false)?);
    }
    p.expect(b')')?;
    let return_type = p.parse_java_type_signature(true)?;
    let mut throws_types = Vec::new();
    while p.peek() == Some(b'^') {
        p.expect(b'^')?;
        match p.peek() {
            Some(b'L' | b'T') => throws_types.push(p.parse_field_type_signature()?),
            _ => return Err(p.err()),
        }
    }
    if !p.is_eof() {
        return Err(p.err());
    }
    Ok(MethodSignature {
        type_params,
        param_types,
        return_type,
        throws_types,
    })
}

struct SigParser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> SigParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn err(&self) -> ClassParseError {
        ClassParseError::InvalidSignature(self.input.to_string())
    }

    fn enter(&mut self) -> Result<(), ClassParseError> {
        self.depth += 1;
        if self.depth > MAX_SIGNATURE_DEPTH {
            return Err(self.err());
        }
        Ok(())
    }

    fn exit(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn expect(&mut self, expected: u8) -> Result<(), ClassParseError> {
        if self.peek() == Some(expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(self.err())
        }
    }

    fn read_identifier(&mut self) -> Result<&'a str, ClassParseError> {
        let start = self.pos;
        let rest = &self.input[start..];
        let mut end_rel = rest.len();
        for (idx, ch) in rest.char_indices() {
            if matches!(ch, '.' | ';' | '[' | '/' | '<' | '>' | ':') {
                end_rel = idx;
                break;
            }
            if ch.is_control()
                || ch.is_whitespace()
                || matches!(ch, '(' | ')' | '*' | '+' | '^')
            {
                return Err(self.err());
            }
        }
        if end_rel == 0 {
            return Err(self.err());
        }
        self.pos = start + end_rel;
        Ok(&self.input[start..self.pos])
    }

    fn parse_type_parameters_opt(&mut self) -> Result<Vec<TypeParamDecl>, ClassParseError> {
        if self.peek() != Some(b'<') {
            return Ok(Vec::new());
        }
        self.enter()?;
        self.pos += 1;
        let mut params = Vec::new();
        while self.peek() != Some(b'>') {
            if self.is_eof() {
                return Err(self.err());
            }
            let name = self.read_identifier()?.to_string();
            self.expect(b':')?;
            let mut bounds = Vec::new();
            if matches!(self.peek(), Some(b'L' | b'[' | b'T')) {
                bounds.push(self.parse_field_type_signature()?);
            }
            while self.peek() == Some(b':') {
                self.pos += 1;
                bounds.push(self.parse_field_type_signature()?);
            }
            params.push(TypeParamDecl { name, bounds });
        }
        if params.is_empty() {
            return Err(self.err());
        }
        self.expect(b'>')?;
        self.exit();
        Ok(params)
    }

    fn parse_class_type_signature(&mut self) -> Result<GenericType, ClassParseError> {
        self.enter()?;
        self.expect(b'L')?;
        let mut pkg_parts: Vec<&str> = Vec::new();
        let mut ident = self.read_identifier()?;
        while self.peek() == Some(b'/') {
            pkg_parts.push(ident);
            self.pos += 1;
            ident = self.read_identifier()?;
        }
        let type_args = self.parse_type_arguments_opt()?;
        let mut full_fqn = if pkg_parts.is_empty() {
            canonicalize_internal_name(ident)
        } else {
            format!("{}.{}", pkg_parts.join("."), canonicalize_internal_name(ident))
        };
        let mut current = GenericType::Class {
            fqn: full_fqn.clone(),
            type_args,
            outer: None,
        };
        while self.peek() == Some(b'.') {
            self.pos += 1;
            let inner_ident = self.read_identifier()?;
            let inner_args = self.parse_type_arguments_opt()?;
            full_fqn = format!("{full_fqn}.{}", canonicalize_internal_name(inner_ident));
            current = GenericType::Class {
                fqn: full_fqn.clone(),
                type_args: inner_args,
                outer: Some(Box::new(current)),
            };
        }
        self.expect(b';')?;
        self.exit();
        Ok(current)
    }

    fn parse_type_arguments_opt(&mut self) -> Result<Vec<TypeArgument>, ClassParseError> {
        if self.peek() != Some(b'<') {
            return Ok(Vec::new());
        }
        self.enter()?;
        self.pos += 1;
        let mut args = Vec::new();
        while self.peek() != Some(b'>') {
            if self.is_eof() {
                return Err(self.err());
            }
            let arg = match self.peek() {
                Some(b'*') => {
                    self.pos += 1;
                    TypeArgument::Wildcard
                }
                Some(b'+') => {
                    self.pos += 1;
                    TypeArgument::Extends(self.parse_field_type_signature()?)
                }
                Some(b'-') => {
                    self.pos += 1;
                    TypeArgument::Super(self.parse_field_type_signature()?)
                }
                _ => TypeArgument::Exact(self.parse_field_type_signature()?),
            };
            args.push(arg);
        }
        if args.is_empty() {
            return Err(self.err());
        }
        self.expect(b'>')?;
        self.exit();
        Ok(args)
    }

    fn parse_field_type_signature(&mut self) -> Result<GenericType, ClassParseError> {
        self.enter()?;
        let res = match self.peek() {
            Some(b'L') => self.parse_class_type_signature(),
            Some(b'T') => {
                self.pos += 1;
                let name = self.read_identifier()?.to_string();
                self.expect(b';')?;
                Ok(GenericType::TypeVariable(name))
            }
            Some(b'[') => {
                self.pos += 1;
                let inner = self.parse_java_type_signature(false)?;
                Ok(GenericType::Array(Box::new(inner)))
            }
            _ => Err(self.err()),
        };
        self.exit();
        res
    }

    fn parse_java_type_signature(&mut self, allow_void: bool) -> Result<GenericType, ClassParseError> {
        self.enter()?;
        let res = match self.peek() {
            Some(b'B') => {
                self.pos += 1;
                Ok(GenericType::Primitive("byte".to_string()))
            }
            Some(b'C') => {
                self.pos += 1;
                Ok(GenericType::Primitive("char".to_string()))
            }
            Some(b'D') => {
                self.pos += 1;
                Ok(GenericType::Primitive("double".to_string()))
            }
            Some(b'F') => {
                self.pos += 1;
                Ok(GenericType::Primitive("float".to_string()))
            }
            Some(b'I') => {
                self.pos += 1;
                Ok(GenericType::Primitive("int".to_string()))
            }
            Some(b'J') => {
                self.pos += 1;
                Ok(GenericType::Primitive("long".to_string()))
            }
            Some(b'S') => {
                self.pos += 1;
                Ok(GenericType::Primitive("short".to_string()))
            }
            Some(b'Z') => {
                self.pos += 1;
                Ok(GenericType::Primitive("boolean".to_string()))
            }
            Some(b'V') if allow_void => {
                self.pos += 1;
                Ok(GenericType::Primitive("void".to_string()))
            }
            Some(b'L' | b'T' | b'[') => self.parse_field_type_signature(),
            _ => Err(self.err()),
        };
        self.exit();
        res
    }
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
