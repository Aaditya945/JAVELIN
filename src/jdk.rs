use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use flate2::bufread::ZlibDecoder;
use zip::ZipArchive;

use crate::classfile::{canonicalize_internal_name, parse_class_bytes, parse_module_exports};
use crate::classpath::{ClassOrigin, ClasspathEntry, MAX_CLASS_ENTRY_BYTES};

/// Default maximum number of parsed JDK `.class` entries kept in memory at once.
pub const DEFAULT_JDK_CACHE_CAPACITY: usize = 256;

/// OpenJDK `CompressedResourceHeader` magic (`0xCAFEFAFA`) and fixed size (`29` bytes).
pub const JIMAGE_COMPRESSED_HEADER_MAGIC: u32 = 0xCAFE_FAFA;
pub const JIMAGE_COMPRESSED_HEADER_SIZE: usize = 29;

/// Returns `true` if `path` has a `.jmod` extension (case-insensitive, safe for non-UTF-8 paths).
pub fn is_jmod_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("jmod"))
        .unwrap_or(false)
}

#[derive(Debug, Clone, Default)]
pub struct JdkConfig {
    pub explicit_home: Option<PathBuf>,
    pub workspace_roots: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JdkDiscoveryStatus {
    Selected,
    NoJdkFound,
    UnsupportedLegacyJdk8(PathBuf),
    ConflictingMultiRootVersions(Vec<(PathBuf, u32)>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JimageDiagnostics {
    pub uncompressed_indexed: usize,
    pub compressed_zip_indexed: usize,
    pub unsupported_compressed: usize,
    pub malformed_entries: usize,
    pub filtered_non_exported: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JimageLoadError {
    IoError,
    MalformedHeader,
    SizeLimitExceeded,
    UnsupportedCompression(String),
    DecompressFailed,
    ParseFailed,
}

#[derive(Debug, Clone)]
pub struct JdkInstallation {
    pub home: PathBuf,
    pub version: Option<u32>,
    pub project_target_version: Option<u32>,
    pub jmods_dir: Option<PathBuf>,
    pub modules_file: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub enum JdkClassLocation {
    Jmod {
        jmod_path: PathBuf,
        entry_name: String,
        module: String,
    },
    JimageUncompressed {
        modules_path: PathBuf,
        offset: u64,
        size: usize,
        module: String,
    },
    JimageCompressedZip {
        modules_path: PathBuf,
        offset: u64,
        compressed_size: usize,
        uncompressed_size: usize,
        module: String,
    },
    JimageUnsupported {
        decompressor: String,
    },
}

/// Bounded Least-Recently-Used cache for parsed JDK `ClasspathEntry` values.
///
/// `capacity == 0` disables caching (`get` always misses, `insert` is a no-op).
#[derive(Debug)]
struct BoundedLruCache {
    capacity: usize,
    entries: HashMap<String, ClasspathEntry>,
    order: VecDeque<String>,
}

impl BoundedLruCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, key: &str) -> Option<ClasspathEntry> {
        if self.capacity == 0 {
            return None;
        }
        let val = self.entries.get(key)?.clone();
        self.touch(key);
        Some(val)
    }

    fn insert(&mut self, key: String, val: ClasspathEntry) {
        if self.capacity == 0 {
            return;
        }
        if self.entries.contains_key(&key) {
            self.entries.insert(key.clone(), val);
            self.touch(&key);
            return;
        }
        while self.entries.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, val);
    }

    fn touch(&mut self, key: &str) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.to_string());
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Lazy, bounded-memory index over a real modular JDK 9+ installation (`jmods/` or `lib/modules`).
///
/// Notes & documented M3.2.1 boundaries:
/// - JDK 8 (`rt.jar`) is explicitly unsupported in M3.2.1; modular JDK 9+ layout is required.
/// - `project_target_version` is tracked separately from the installed JDK `version`, while full
///   `lib/ct.sym` `--release` API filtering is deferred to a later milestone.
/// - Compressed `jimage` resources support OpenJDK's 29-byte `0xCAFEFAFA` `"zip"` decompressor;
///   `"compact-cp"` (`StringSharingDecompressor`) and non-terminal chained compressions return
///   `JimageLoadError::UnsupportedCompression` rather than silently succeeding.
#[derive(Debug)]
pub struct JdkIndex {
    pub installation: JdkInstallation,
    index: HashMap<String, JdkClassLocation>,
    pub jimage_diagnostics: JimageDiagnostics,
    cache: Mutex<BoundedLruCache>,
}

impl JdkIndex {
    pub fn from_installation(installation: JdkInstallation) -> Self {
        Self::from_installation_with_capacity(installation, DEFAULT_JDK_CACHE_CAPACITY)
    }

    pub fn from_installation_with_capacity(
        installation: JdkInstallation,
        cache_capacity: usize,
    ) -> Self {
        let mut index = HashMap::new();
        let mut diag = JimageDiagnostics::default();
        if let Some(ref jmods_dir) = installation.jmods_dir {
            index_jmods_dir(jmods_dir, &mut index, &mut diag);
        } else if let Some(ref modules_file) = installation.modules_file {
            index_jimage_file(modules_file, &mut index, &mut diag);
        }

        Self {
            installation,
            index,
            jimage_diagnostics: diag,
            cache: Mutex::new(BoundedLruCache::new(cache_capacity)),
        }
    }

    pub fn from_locations_for_test(
        home: PathBuf,
        locations: HashMap<String, JdkClassLocation>,
        cache_capacity: usize,
    ) -> Self {
        Self {
            installation: JdkInstallation {
                home,
                version: None,
                project_target_version: None,
                jmods_dir: None,
                modules_file: None,
            },
            index: locations,
            jimage_diagnostics: JimageDiagnostics::default(),
            cache: Mutex::new(BoundedLruCache::new(cache_capacity)),
        }
    }

    pub fn indexed_class_count(&self) -> usize {
        self.index.len()
    }

    pub fn cache_len(&self) -> usize {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn contains_class(&self, fqn: &str) -> bool {
        self.index.contains_key(fqn)
    }

    pub fn try_load_class(&self, fqn: &str) -> Result<Option<ClasspathEntry>, JimageLoadError> {
        {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = guard.get(fqn) {
                return Ok(Some(hit));
            }
        }

        let Some(loc) = self.index.get(fqn).cloned() else {
            return Ok(None);
        };
        let entry = load_jdk_class_entry(&loc)?;

        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = guard.get(fqn) {
            return Ok(Some(hit));
        }
        guard.insert(fqn.to_string(), entry.clone());
        Ok(Some(entry))
    }

    pub fn get_or_load_class(&self, fqn: &str) -> Option<ClasspathEntry> {
        self.try_load_class(fqn).ok().flatten()
    }
}

fn is_legacy_jdk8_layout(home: &Path) -> bool {
    home.is_dir()
        && (home.join("jre").join("lib").join("rt.jar").is_file()
            || home.join("lib").join("rt.jar").is_file())
        && !home.join("jmods").is_dir()
        && !home.join("lib").join("modules").is_file()
}

/// Discovers the best matching modular JDK 9+ installation for the workspace.
pub fn discover_jdk_with_status(config: &JdkConfig) -> (Option<JdkInstallation>, JdkDiscoveryStatus) {
    let target_version = detect_project_java_version(&config.workspace_roots);

    if let Some(ref explicit) = config.explicit_home {
        if is_legacy_jdk8_layout(explicit) {
            return (
                None,
                JdkDiscoveryStatus::UnsupportedLegacyJdk8(explicit.clone()),
            );
        }
        if let Some(mut inst) = validate_jdk_home(explicit) {
            inst.project_target_version = target_version;
            return (Some(inst), JdkDiscoveryStatus::Selected);
        }
        return (None, JdkDiscoveryStatus::NoJdkFound);
    }

    if config.workspace_roots.len() > 1 {
        let mut per_root: Vec<(PathBuf, u32)> = Vec::new();
        for root in &config.workspace_roots {
            if let Some(v) = detect_project_java_version(std::slice::from_ref(root)) {
                per_root.push((root.clone(), v));
            }
        }
        let distinct: HashSet<u32> = per_root.iter().map(|(_, v)| *v).collect();
        if distinct.len() > 1 {
            return (
                None,
                JdkDiscoveryStatus::ConflictingMultiRootVersions(per_root),
            );
        }
    }

    if target_version == Some(8) {
        if let Some(java_home) = std::env::var_os("JAVA_HOME") {
            let p = PathBuf::from(java_home);
            if is_legacy_jdk8_layout(&p) {
                return (None, JdkDiscoveryStatus::UnsupportedLegacyJdk8(p));
            }
        }
    }

    let candidates = collect_candidate_jdk_homes();

    if let Some(target) = target_version {
        for cand in &candidates {
            if let Some(mut inst) = validate_jdk_home(cand) {
                if inst.version == Some(target) {
                    inst.project_target_version = Some(target);
                    return (Some(inst), JdkDiscoveryStatus::Selected);
                }
            }
        }
    }

    if let Some(java_home) = std::env::var_os("JAVA_HOME") {
        let p = PathBuf::from(java_home);
        if let Some(mut inst) = validate_jdk_home(&p) {
            inst.project_target_version = target_version;
            return (Some(inst), JdkDiscoveryStatus::Selected);
        }
    }

    if let Some(path_jdk) = find_jdk_on_path() {
        if let Some(mut inst) = validate_jdk_home(&path_jdk) {
            inst.project_target_version = target_version;
            return (Some(inst), JdkDiscoveryStatus::Selected);
        }
    }

    for cand in &candidates {
        if let Some(mut inst) = validate_jdk_home(cand) {
            inst.project_target_version = target_version;
            return (Some(inst), JdkDiscoveryStatus::Selected);
        }
    }

    for cand in candidates {
        if is_legacy_jdk8_layout(&cand) {
            return (None, JdkDiscoveryStatus::UnsupportedLegacyJdk8(cand));
        }
    }

    (None, JdkDiscoveryStatus::NoJdkFound)
}

pub fn discover_jdk(config: &JdkConfig) -> Option<JdkInstallation> {
    discover_jdk_with_status(config).0
}

pub fn validate_jdk_home(home: &Path) -> Option<JdkInstallation> {
    if !home.is_dir() {
        return None;
    }
    let jmods_candidate = home.join("jmods");
    let jmods_dir = if jmods_candidate.is_dir()
        && std::fs::read_dir(&jmods_candidate)
            .ok()
            .map(|mut rd| {
                rd.any(|e| {
                    e.ok()
                        .map(|f| is_jmod_path(&f.path()))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    {
        Some(jmods_candidate)
    } else {
        None
    };

    let modules_candidate = home.join("lib").join("modules");
    let modules_file = if modules_candidate.is_file() {
        Some(modules_candidate)
    } else {
        None
    };

    if jmods_dir.is_none() && modules_file.is_none() {
        return None;
    }

    let version = parse_jdk_major_version(home);
    Some(JdkInstallation {
        home: home.to_path_buf(),
        version,
        project_target_version: None,
        jmods_dir,
        modules_file,
    })
}

fn parse_jdk_major_version(home: &Path) -> Option<u32> {
    let release_path = home.join("release");
    if let Ok(content) = std::fs::read_to_string(release_path) {
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("JAVA_VERSION=") {
                if let Some(parsed) = parse_version_major(rest) {
                    return Some(parsed);
                }
            }
        }
    }
    let dir_name = home.file_name().and_then(|n| n.to_str())?;
    parse_version_major(dir_name)
}

/// Parses Java major versions from standard, legacy (`1.8`), vendor-prefixed (`temurin-17.0.9`,
/// `zulu-21`), and suffixed (`17-ea`, `21.0.2`) strings, rejecting invalid values.
pub fn parse_version_major(ver: &str) -> Option<u32> {
    let clean = ver.trim().trim_matches('"');
    if clean.is_empty() {
        return None;
    }

    for token in clean.split(['-', '_', '+', ' ', '/']) {
        if token.is_empty() {
            continue;
        }
        let dot_parts: Vec<&str> = token.split('.').collect();
        if dot_parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        {
            let first: u32 = dot_parts[0].parse().ok()?;
            if first == 1 {
                if let Some(sec_str) = dot_parts.get(1) {
                    let sec: u32 = sec_str.parse().ok()?;
                    if (5..=99).contains(&sec) {
                        return Some(sec);
                    }
                }
                return None;
            }
            if (5..=99).contains(&first) {
                return Some(first);
            }
            return None;
        }
    }
    None
}

fn extract_xml_tag_value(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)?;
    let after = &xml[start + open.len()..];
    let end = after.find(&close)?;
    Some(after[..end].trim().to_string())
}

pub fn detect_project_java_version(roots: &[PathBuf]) -> Option<u32> {
    for root in roots {
        if let Ok(jv) = std::fs::read_to_string(root.join(".java-version")) {
            if let Some(v) = parse_version_major(jv.trim()) {
                return Some(v);
            }
        }
        if let Ok(pom) = std::fs::read_to_string(root.join("pom.xml")) {
            for tag in [
                "maven.compiler.release",
                "maven.compiler.source",
                "maven.compiler.target",
                "java.version",
            ] {
                if let Some(val) = extract_xml_tag_value(&pom, tag) {
                    if let Some(v) = parse_version_major(&val) {
                        return Some(v);
                    }
                }
            }
            if let Some(pos) = pom.find("maven-compiler-plugin") {
                let after = &pom[pos..];
                if let Some(cfg_start) = after.find("<configuration>") {
                    let cfg_after = &after[cfg_start..];
                    if let Some(cfg_end) = cfg_after.find("</configuration>") {
                        let cfg = &cfg_after[..cfg_end];
                        for tag in ["release", "source", "target"] {
                            if let Some(val) = extract_xml_tag_value(cfg, tag) {
                                if let Some(v) = parse_version_major(&val) {
                                    return Some(v);
                                }
                            }
                        }
                    }
                }
            }
        }
        for gradle_name in ["build.gradle", "build.gradle.kts"] {
            if let Ok(gradle) = std::fs::read_to_string(root.join(gradle_name)) {
                for line in gradle.lines() {
                    let trimmed = line.trim();
                    if let Some(pos) = trimmed.find("JavaLanguageVersion.of(") {
                        let rest = &trimmed[pos + "JavaLanguageVersion.of(".len()..];
                        let inner: String = rest.chars().take_while(|&c| c != ')').collect();
                        if let Some(v) = parse_version_major(&inner) {
                            return Some(v);
                        }
                    }
                    if trimmed.starts_with("sourceCompatibility")
                        || trimmed.starts_with("targetCompatibility")
                    {
                        if let Some(pos) = trimmed.find("JavaVersion.VERSION_") {
                            let ver_part = &trimmed[pos + "JavaVersion.VERSION_".len()..];
                            let tok: String = ver_part
                                .chars()
                                .take_while(|c| c.is_ascii_digit() || *c == '_')
                                .collect();
                            let dotted = tok.replace('_', ".");
                            if let Some(v) = parse_version_major(&dotted) {
                                return Some(v);
                            }
                        }
                        if let Some(eq) = trimmed.find('=') {
                            let rhs = trimmed[eq + 1..]
                                .trim()
                                .trim_matches(|c| c == '\'' || c == '"');
                            if let Some(v) = parse_version_major(rhs) {
                                return Some(v);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

pub fn find_jdk_on_path() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let exe_names = if cfg!(windows) {
        ["javac.exe", "java.exe"]
    } else {
        ["javac", "java"]
    };
    for dir in std::env::split_paths(&path_var) {
        for exe in exe_names {
            let candidate = dir.join(exe);
            if candidate.is_file() {
                let resolved = std::fs::canonicalize(&candidate).unwrap_or(candidate);
                if let Some(bin_dir) = resolved.parent() {
                    if let Some(home) = bin_dir.parent() {
                        return Some(home.to_path_buf());
                    }
                }
            }
        }
    }
    None
}

fn collect_candidate_jdk_homes() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(java_home) = std::env::var_os("JAVA_HOME") {
        out.push(PathBuf::from(java_home));
    }
    if let Some(path_jdk) = find_jdk_on_path() {
        out.push(path_jdk);
    }

    let mut parent_dirs: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        for sub in [
            r"C:\Program Files\Java",
            r"C:\Program Files\Eclipse Adoptium",
            r"C:\Program Files\Microsoft",
            r"C:\Program Files\Amazon Corretto",
            r"C:\Program Files\Zulu",
        ] {
            parent_dirs.push(PathBuf::from(sub));
        }
    } else {
        parent_dirs.push(PathBuf::from("/usr/lib/jvm"));
        parent_dirs.push(PathBuf::from("/Library/Java/JavaVirtualMachines"));
    }

    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        let h = PathBuf::from(home);
        parent_dirs.push(h.join(".jdks"));
        parent_dirs.push(h.join(".sdkman").join("candidates").join("java"));
    }

    for parent in parent_dirs {
        if let Ok(entries) = std::fs::read_dir(&parent) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let mac_home = p.join("Contents").join("Home");
                    if mac_home.is_dir() {
                        out.push(mac_home);
                    } else {
                        out.push(p);
                    }
                }
            }
        }
    }

    out.sort();
    out.dedup();
    out
}

struct OffsetReader {
    file: File,
    base_offset: u64,
}

impl OffsetReader {
    fn open_jmod(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let mut magic = [0u8; 4];
        let n = file.read(&mut magic)?;
        let base_offset = if n >= 2 && &magic[..2] == b"JM" {
            4
        } else {
            0
        };
        file.seek(SeekFrom::Start(base_offset))?;
        Ok(Self { file, base_offset })
    }
}

impl Read for OffsetReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl Seek for OffsetReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(off) => self
                .base_offset
                .checked_add(off)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"))?,
            SeekFrom::End(off) => {
                let end = self.file.seek(SeekFrom::End(0))?;
                let adjusted = end as i128 + off as i128;
                if adjusted < self.base_offset as i128 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "seek before jmod zip start",
                    ));
                }
                adjusted as u64
            }
            SeekFrom::Current(off) => {
                let cur = self.file.stream_position()?;
                let adjusted = cur as i128 + off as i128;
                if adjusted < self.base_offset as i128 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "seek before jmod zip start",
                    ));
                }
                adjusted as u64
            }
        };
        let actual = self.file.seek(SeekFrom::Start(target))?;
        Ok(actual.saturating_sub(self.base_offset))
    }
}

fn package_of_internal(internal: &str) -> String {
    match internal.rsplit_once('/') {
        Some((pkg, _)) => canonicalize_internal_name(pkg),
        None => String::new(),
    }
}

fn index_jmods_dir(
    jmods_dir: &Path,
    out: &mut HashMap<String, JdkClassLocation>,
    diag: &mut JimageDiagnostics,
) {
    let Ok(entries) = std::fs::read_dir(jmods_dir) else {
        return;
    };
    let mut jmod_paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_jmod_path(p))
        .collect();
    jmod_paths.sort();

    for jmod_path in jmod_paths {
        let module = jmod_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("jdk")
            .to_string();
        let Ok(reader) = OffsetReader::open_jmod(&jmod_path) else {
            continue;
        };
        let Ok(mut archive) = ZipArchive::new(reader) else {
            continue;
        };

        let module_exports: Option<HashSet<String>> = {
            let mut parsed_exports = None;
            if let Ok(entry) = archive.by_name("classes/module-info.class") {
                if entry.size() <= MAX_CLASS_ENTRY_BYTES as u64 {
                    let mut buf = Vec::new();
                    let mut limited = entry.take((MAX_CLASS_ENTRY_BYTES + 1) as u64);
                    if limited.read_to_end(&mut buf).is_ok() && buf.len() <= MAX_CLASS_ENTRY_BYTES {
                        if let Ok(exports) = parse_module_exports(&buf) {
                            parsed_exports = Some(exports.unqualified_packages);
                        }
                    }
                }
            }
            parsed_exports
        };

        let names: Vec<String> = archive.file_names().map(|s| s.to_string()).collect();
        for name in names {
            let Some(rel) = name.strip_prefix("classes/") else {
                continue;
            };
            if !rel.ends_with(".class")
                || rel.ends_with("module-info.class")
                || rel.ends_with("package-info.class")
            {
                continue;
            }
            let internal = &rel[..rel.len() - ".class".len()];
            if let Some(ref allowed) = module_exports {
                let pkg = package_of_internal(internal);
                if !allowed.contains(&pkg) {
                    diag.filtered_non_exported += 1;
                    continue;
                }
            }
            let fqn = canonicalize_internal_name(internal);
            out.entry(fqn).or_insert_with(|| JdkClassLocation::Jmod {
                jmod_path: jmod_path.clone(),
                entry_name: name,
                module: module.clone(),
            });
        }
    }
}

fn read_endian_u32(buf: &[u8], off: usize, is_be: bool) -> u32 {
    let b = [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]];
    if is_be {
        u32::from_be_bytes(b)
    } else {
        u32::from_le_bytes(b)
    }
}

fn read_endian_u64(buf: &[u8], off: usize, is_be: bool) -> u64 {
    let b = [
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ];
    if is_be {
        u64::from_be_bytes(b)
    } else {
        u64::from_le_bytes(b)
    }
}

/// Indexes OpenJDK `lib/modules` (`jimage`), supporting uncompressed and OpenJDK 29-byte
/// `0xCAFEFAFA` (`CompressedResourceHeader`) `"zip"`-compressed resources, enforcing
/// `module-info.class` export filtering and strict bounds/decompression-bomb protections.
fn index_jimage_file(
    modules_path: &Path,
    out: &mut HashMap<String, JdkClassLocation>,
    diag: &mut JimageDiagnostics,
) {
    let Ok(mut file) = File::open(modules_path) else {
        return;
    };
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut header = [0u8; 28];
    if file.read_exact(&mut header).is_err() {
        return;
    }
    let be_magic = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let le_magic = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let is_be = if be_magic == 0xCAFE_DADA {
        true
    } else if le_magic == 0xCAFE_DADA {
        false
    } else {
        diag.malformed_entries += 1;
        return;
    };

    let table_length = read_endian_u32(&header, 16, is_be) as usize;
    let locations_size = read_endian_u32(&header, 20, is_be) as usize;
    let strings_size = read_endian_u32(&header, 24, is_be) as usize;

    if table_length > 2_000_000
        || locations_size > 64 * 1024 * 1024
        || strings_size > 64 * 1024 * 1024
    {
        diag.malformed_entries += 1;
        return;
    }

    let tables_bytes = table_length.saturating_mul(8);
    let data_offset = 28u64
        .saturating_add(tables_bytes as u64)
        .saturating_add(locations_size as u64)
        .saturating_add(strings_size as u64);

    if data_offset > file_len {
        diag.malformed_entries += 1;
        return;
    }

    if file
        .seek(SeekFrom::Start(28 + tables_bytes as u64))
        .is_err()
    {
        return;
    }
    let mut locations = vec![0u8; locations_size];
    if file.read_exact(&mut locations).is_err() {
        return;
    }
    let mut strings = vec![0u8; strings_size];
    if file.read_exact(&mut strings).is_err() {
        return;
    }

    let get_str = |off: usize| -> Option<&str> {
        let slice = strings.get(off..)?;
        let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        std::str::from_utf8(&slice[..nul]).ok()
    };

    struct PendingEntry {
        fqn: String,
        pkg: String,
        module: String,
        loc: JdkClassLocation,
    }

    let mut module_exports: HashMap<String, HashSet<String>> = HashMap::new();
    let mut pending_classes: Vec<PendingEntry> = Vec::new();

    let mut pos = 0usize;
    while pos < locations.len() {
        let mut module_off: Option<usize> = None;
        let mut parent_off: Option<usize> = None;
        let mut base_off: Option<usize> = None;
        let mut ext_off: Option<usize> = None;
        let mut res_off: u64 = 0;
        let mut compressed: u64 = 0;
        let mut uncompressed: u64 = 0;

        while pos < locations.len() {
            let tag = locations[pos];
            pos += 1;
            if tag == 0 {
                break;
            }
            let kind = tag >> 3;
            let len = ((tag & 0x07) + 1) as usize;
            if pos + len > locations.len() {
                diag.malformed_entries += 1;
                return;
            }
            let mut val: u64 = 0;
            for &b in &locations[pos..pos + len] {
                val = (val << 8) | (b as u64);
            }
            pos += len;
            match kind {
                1 => module_off = Some(val as usize),
                2 => parent_off = Some(val as usize),
                3 => base_off = Some(val as usize),
                4 => ext_off = Some(val as usize),
                5 => res_off = val,
                6 => compressed = val,
                7 => uncompressed = val,
                _ => {}
            }
        }

        let ext = ext_off.and_then(get_str).unwrap_or("");
        if ext != "class" {
            continue;
        }
        let base = base_off.and_then(get_str).unwrap_or("");
        if base.is_empty() || base == "package-info" {
            continue;
        }
        let module = module_off.and_then(get_str).unwrap_or("jdk").to_string();
        let parent = parent_off.and_then(get_str).unwrap_or("");

        let Some(abs_offset) = data_offset.checked_add(res_off) else {
            diag.malformed_entries += 1;
            continue;
        };

        let loc_opt = if compressed == 0 {
            if uncompressed == 0 || uncompressed > MAX_CLASS_ENTRY_BYTES as u64 {
                diag.malformed_entries += 1;
                continue;
            }
            if abs_offset
                .checked_add(uncompressed)
                .map(|e| e > file_len)
                .unwrap_or(true)
            {
                diag.malformed_entries += 1;
                continue;
            }
            diag.uncompressed_indexed += 1;
            Some(JdkClassLocation::JimageUncompressed {
                modules_path: modules_path.to_path_buf(),
                offset: abs_offset,
                size: uncompressed as usize,
                module: module.clone(),
            })
        } else {
            // OpenJDK 29-byte CompressedResourceHeader (0xCAFEFAFA)
            if compressed < JIMAGE_COMPRESSED_HEADER_SIZE as u64
                || compressed > MAX_CLASS_ENTRY_BYTES as u64
                || uncompressed > MAX_CLASS_ENTRY_BYTES as u64
                || abs_offset
                    .checked_add(compressed)
                    .map(|e| e > file_len)
                    .unwrap_or(true)
            {
                diag.malformed_entries += 1;
                continue;
            }
            let mut rh = [0u8; JIMAGE_COMPRESSED_HEADER_SIZE];
            if file.seek(SeekFrom::Start(abs_offset)).is_err() || file.read_exact(&mut rh).is_err() {
                diag.malformed_entries += 1;
                continue;
            }
            let rh_magic = read_endian_u32(&rh, 0, is_be);
            let rh_comp_size = read_endian_u64(&rh, 4, is_be);
            let rh_uncomp_size = read_endian_u64(&rh, 12, is_be);
            let decomp_name_off = read_endian_u32(&rh, 20, is_be) as usize;
            let content_off = read_endian_u32(&rh, 24, is_be) as usize;
            let is_terminal = rh[28];

            if rh_magic != JIMAGE_COMPRESSED_HEADER_MAGIC {
                diag.malformed_entries += 1;
                continue;
            }
            if rh_uncomp_size > MAX_CLASS_ENTRY_BYTES as u64
                || rh_comp_size > MAX_CLASS_ENTRY_BYTES as u64
                || (JIMAGE_COMPRESSED_HEADER_SIZE as u64)
                    .checked_add(rh_comp_size)
                    .map(|total| total > compressed)
                    .unwrap_or(true)
            {
                diag.malformed_entries += 1;
                continue;
            }
            // OpenJDK CompressedResourceHeader uses 0xFFFF_FFFF (-1) as the sentinel for
            // absent optional decompressor configuration, and 0 for empty string offset.
            if content_off != u32::MAX as usize && content_off != 0 && get_str(content_off).is_none()
            {
                diag.malformed_entries += 1;
                continue;
            }
            let Some(decomp_name) = get_str(decomp_name_off) else {
                diag.malformed_entries += 1;
                continue;
            };
            if is_terminal == 0 {
                diag.unsupported_compressed += 1;
                Some(JdkClassLocation::JimageUnsupported {
                    decompressor: format!("chained:{decomp_name}"),
                })
            } else if decomp_name == "zip" {
                diag.compressed_zip_indexed += 1;
                Some(JdkClassLocation::JimageCompressedZip {
                    modules_path: modules_path.to_path_buf(),
                    offset: abs_offset + JIMAGE_COMPRESSED_HEADER_SIZE as u64,
                    compressed_size: rh_comp_size as usize,
                    uncompressed_size: rh_uncomp_size as usize,
                    module: module.clone(),
                })
            } else {
                diag.unsupported_compressed += 1;
                Some(JdkClassLocation::JimageUnsupported {
                    decompressor: decomp_name.to_string(),
                })
            }
        };

        let Some(loc) = loc_opt else {
            continue;
        };

        if base == "module-info" && parent.is_empty() {
            if let Ok(raw) = read_raw_jimage_bytes(&loc) {
                if let Ok(exports) = parse_module_exports(&raw) {
                    module_exports.insert(module, exports.unqualified_packages);
                }
            }
            continue;
        }

        let internal = if parent.is_empty() {
            base.to_string()
        } else {
            format!("{parent}/{base}")
        };
        let pkg = package_of_internal(&internal);
        let fqn = canonicalize_internal_name(&internal);
        pending_classes.push(PendingEntry {
            fqn,
            pkg,
            module,
            loc,
        });
    }

    for item in pending_classes {
        if let Some(allowed) = module_exports.get(&item.module) {
            if !allowed.contains(&item.pkg) {
                diag.filtered_non_exported += 1;
                continue;
            }
        }
        out.entry(item.fqn).or_insert(item.loc);
    }
}

fn read_raw_jimage_bytes(loc: &JdkClassLocation) -> Result<Vec<u8>, JimageLoadError> {
    match loc {
        JdkClassLocation::JimageUncompressed {
            modules_path,
            offset,
            size,
            ..
        } => {
            if *size > MAX_CLASS_ENTRY_BYTES {
                return Err(JimageLoadError::SizeLimitExceeded);
            }
            let mut file = File::open(modules_path).map_err(|_| JimageLoadError::IoError)?;
            file.seek(SeekFrom::Start(*offset))
                .map_err(|_| JimageLoadError::IoError)?;
            let mut buf = vec![0u8; *size];
            file.read_exact(&mut buf)
                .map_err(|_| JimageLoadError::IoError)?;
            Ok(buf)
        }
        JdkClassLocation::JimageCompressedZip {
            modules_path,
            offset,
            compressed_size,
            uncompressed_size,
            ..
        } => {
            if *compressed_size > MAX_CLASS_ENTRY_BYTES || *uncompressed_size > MAX_CLASS_ENTRY_BYTES
            {
                return Err(JimageLoadError::SizeLimitExceeded);
            }
            let mut file = File::open(modules_path).map_err(|_| JimageLoadError::IoError)?;
            file.seek(SeekFrom::Start(*offset))
                .map_err(|_| JimageLoadError::IoError)?;
            let limited_src = BufReader::new(file.take(*compressed_size as u64));
            let mut decoder = ZlibDecoder::new(limited_src);
            let mut buf = Vec::with_capacity((*uncompressed_size).min(65536));
            (&mut decoder)
                .take((MAX_CLASS_ENTRY_BYTES + 1) as u64)
                .read_to_end(&mut buf)
                .map_err(|_| JimageLoadError::DecompressFailed)?;
            if buf.len() > MAX_CLASS_ENTRY_BYTES {
                return Err(JimageLoadError::SizeLimitExceeded);
            }
            if buf.len() != *uncompressed_size {
                return Err(JimageLoadError::DecompressFailed);
            }
            // Verify the ZLIB decoder consumed the exact compressed payload and left zero trailing bytes.
            if decoder.total_in() != *compressed_size as u64 {
                return Err(JimageLoadError::DecompressFailed);
            }
            let mut inner = decoder.into_inner();
            if !inner
                .fill_buf()
                .map_err(|_| JimageLoadError::DecompressFailed)?
                .is_empty()
            {
                return Err(JimageLoadError::DecompressFailed);
            }
            Ok(buf)
        }
        JdkClassLocation::JimageUnsupported { decompressor } => {
            Err(JimageLoadError::UnsupportedCompression(decompressor.clone()))
        }
        JdkClassLocation::Jmod { .. } => Err(JimageLoadError::MalformedHeader),
    }
}

fn load_jdk_class_entry(loc: &JdkClassLocation) -> Result<ClasspathEntry, JimageLoadError> {
    match loc {
        JdkClassLocation::Jmod {
            jmod_path,
            entry_name,
            module,
        } => {
            let reader = OffsetReader::open_jmod(jmod_path).map_err(|_| JimageLoadError::IoError)?;
            let mut archive = ZipArchive::new(reader).map_err(|_| JimageLoadError::IoError)?;
            let entry = archive
                .by_name(entry_name)
                .map_err(|_| JimageLoadError::IoError)?;
            if entry.size() > MAX_CLASS_ENTRY_BYTES as u64 {
                return Err(JimageLoadError::SizeLimitExceeded);
            }
            let mut buf = Vec::new();
            let mut limited = entry.take((MAX_CLASS_ENTRY_BYTES + 1) as u64);
            if limited.read_to_end(&mut buf).is_err() || buf.len() > MAX_CLASS_ENTRY_BYTES {
                return Err(JimageLoadError::SizeLimitExceeded);
            }
            let parsed = parse_class_bytes(&buf).map_err(|_| JimageLoadError::ParseFailed)?;
            Ok(ClasspathEntry {
                class: parsed,
                origin: ClassOrigin::Jdk {
                    module: module.clone(),
                },
            })
        }
        JdkClassLocation::JimageUncompressed { module, .. }
        | JdkClassLocation::JimageCompressedZip { module, .. } => {
            let buf = read_raw_jimage_bytes(loc)?;
            let parsed = parse_class_bytes(&buf).map_err(|_| JimageLoadError::ParseFailed)?;
            Ok(ClasspathEntry {
                class: parsed,
                origin: ClassOrigin::Jdk {
                    module: module.clone(),
                },
            })
        }
        JdkClassLocation::JimageUnsupported { decompressor } => {
            Err(JimageLoadError::UnsupportedCompression(decompressor.clone()))
        }
    }
}
