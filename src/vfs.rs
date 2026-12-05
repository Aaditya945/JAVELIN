use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use tower_lsp::lsp_types::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileSource {
    OpenBuffer,
    Disk,
}

#[derive(Debug, Clone)]
pub struct VfsEntry {
    pub file_id: FileId,
    pub uri: Url,
    pub source: FileSource,
    pub text: Arc<str>,
}

/// Normalizes `file://` URIs (including Windows drive-letter casing and `%3A` encoding)
/// so editor URIs and `Url::from_file_path` map to the exact same `FileId`.
pub fn normalize_uri(uri: &Url) -> Url {
    if uri.scheme() != "file" {
        return uri.clone();
    }
    if let Ok(path) = uri.to_file_path() {
        if let Ok(canon) = Url::from_file_path(path) {
            return lowercase_windows_drive(&canon);
        }
    }
    // Fallback string normalization for Windows-style URIs on non-Windows hosts (e.g. `file:///C%3A/...`)
    let raw = uri.as_str();
    if let Some(rest) = raw.strip_prefix("file:///") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 4
            && bytes[0].is_ascii_alphabetic()
            && bytes[1..4].eq_ignore_ascii_case(b"%3A")
        {
            let drive = (bytes[0] as char).to_ascii_lowercase();
            let normalized = format!("file:///{drive}:{}", &rest[4..]);
            if let Ok(u) = Url::parse(&normalized) {
                return u;
            }
        }
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return lowercase_windows_drive(uri);
        }
    }
    uri.clone()
}

fn lowercase_windows_drive(uri: &Url) -> Url {
    let s = uri.as_str();
    if s.starts_with("file:///") && s.as_bytes().get(9) == Some(&b':') {
        let mut owned = s.to_string();
        if let Some(ch) = owned.get_mut(8..9) {
            ch.make_ascii_lowercase();
        }
        if let Ok(norm) = Url::parse(&owned) {
            return norm;
        }
    }
    uri.clone()
}

#[derive(Debug, Default)]
pub struct Vfs {
    next_id: AtomicU32,
    uri_to_id: DashMap<Url, FileId>,
    id_to_entry: DashMap<FileId, VfsEntry>,
}

impl Vfs {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU32::new(1),
            uri_to_id: DashMap::new(),
            id_to_entry: DashMap::new(),
        }
    }

    pub fn get_or_assign_id(&self, uri: &Url) -> FileId {
        let norm = normalize_uri(uri);
        match self.uri_to_id.entry(norm) {
            Entry::Occupied(e) => *e.get(),
            Entry::Vacant(v) => {
                let id = FileId(self.next_id.fetch_add(1, Ordering::Relaxed));
                v.insert(id);
                id
            }
        }
    }

    pub fn file_id(&self, uri: &Url) -> Option<FileId> {
        let norm = normalize_uri(uri);
        self.uri_to_id.get(&norm).map(|r| *r)
    }

    pub fn uri(&self, id: FileId) -> Option<Url> {
        self.id_to_entry.get(&id).map(|r| r.uri.clone())
    }

    pub fn is_open(&self, uri: &Url) -> bool {
        let Some(id) = self.file_id(uri) else {
            return false;
        };
        self.id_to_entry
            .get(&id)
            .map(|e| e.source == FileSource::OpenBuffer)
            .unwrap_or(false)
    }

    pub fn set_open_buffer(&self, uri: &Url, text: Arc<str>) -> FileId {
        let norm = normalize_uri(uri);
        let id = self.get_or_assign_id(&norm);
        self.id_to_entry.insert(
            id,
            VfsEntry {
                file_id: id,
                uri: norm,
                source: FileSource::OpenBuffer,
                text,
            },
        );
        id
    }

    pub fn set_disk_if_not_open(&self, uri: &Url, text: Arc<str>) -> Option<FileId> {
        let norm = normalize_uri(uri);
        let id = self.get_or_assign_id(&norm);
        match self.id_to_entry.entry(id) {
            Entry::Occupied(mut occupied) => {
                if occupied.get().source == FileSource::OpenBuffer {
                    return None;
                }
                occupied.get_mut().text = text;
                Some(id)
            }
            Entry::Vacant(vacant) => {
                vacant.insert(VfsEntry {
                    file_id: id,
                    uri: norm,
                    source: FileSource::Disk,
                    text,
                });
                Some(id)
            }
        }
    }

    pub fn mark_closed(&self, uri: &Url, disk_text: Option<Arc<str>>) -> Option<FileId> {
        let norm = normalize_uri(uri);
        let id = self.file_id(&norm)?;
        match disk_text {
            Some(text) => {
                self.id_to_entry.insert(
                    id,
                    VfsEntry {
                        file_id: id,
                        uri: norm,
                        source: FileSource::Disk,
                        text,
                    },
                );
            }
            None => {
                self.id_to_entry.remove(&id);
                self.uri_to_id.remove(&norm);
            }
        }
        Some(id)
    }

    /// Atomically removes a file ONLY if it is disk-backed (not `OpenBuffer`),
    /// checking `source` under the `id_to_entry` shard lock.
    pub fn remove_disk_file(&self, uri: &Url) -> Option<FileId> {
        let norm = normalize_uri(uri);
        let id = self.uri_to_id.get(&norm).map(|r| *r)?;
        match self.id_to_entry.entry(id) {
            Entry::Occupied(occupied) => {
                if occupied.get().source == FileSource::OpenBuffer {
                    return None;
                }
                occupied.remove();
                self.uri_to_id.remove_if(&norm, |_, v| *v == id);
                Some(id)
            }
            Entry::Vacant(_) => None,
        }
    }

    pub fn disk_files_under_prefix(&self, dir_uri: &Url) -> Vec<Url> {
        let norm_dir = normalize_uri(dir_uri);
        if let Ok(dir_path) = norm_dir.to_file_path() {
            return self
                .id_to_entry
                .iter()
                .filter(|e| {
                    e.source == FileSource::Disk
                        && e.uri
                            .to_file_path()
                            .map(|p| p.starts_with(&dir_path))
                            .unwrap_or(false)
                })
                .map(|e| e.uri.clone())
                .collect();
        }
        let mut prefix = norm_dir.to_string();
        if !prefix.ends_with('/') {
            prefix.push('/');
        }
        self.id_to_entry
            .iter()
            .filter(|e| e.source == FileSource::Disk && e.uri.as_str().starts_with(&prefix))
            .map(|e| e.uri.clone())
            .collect()
    }

    pub fn get_entry(&self, id: FileId) -> Option<VfsEntry> {
        self.id_to_entry.get(&id).map(|e| e.clone())
    }

    pub fn get_text(&self, uri: &Url) -> Option<Arc<str>> {
        let id = self.file_id(uri)?;
        self.id_to_entry.get(&id).map(|e| Arc::clone(&e.text))
    }

    pub fn file_count(&self) -> usize {
        self.id_to_entry.len()
    }
}
