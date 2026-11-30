use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::downloads::DownloadFolders;

const MIN_PIECE_LENGTH: u32 = 16 * 1024;
const MAX_PIECE_LENGTH: u32 = 16 * 1024 * 1024;
const TARGET_PIECES: u64 = 2000;

#[derive(Debug, Clone, Deserialize)]
pub struct CreateTorrentRequest {
    /// Path relative to the download root, as returned by the create browser.
    pub path: String,
    /// Optional display name; defaults to the file or folder name.
    #[serde(default)]
    pub name: Option<String>,
    /// 0 or null means auto.
    #[serde(default)]
    pub piece_length: Option<u32>,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub ignore_dotfiles: bool,
    #[serde(default)]
    pub start_seeding: bool,
    #[serde(default)]
    pub trackers: Vec<String>,
    #[serde(default)]
    pub web_seeds: Vec<String>,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreatedTorrent {
    pub name: String,
    pub info_hash: String,
    pub size: u64,
    pub piece_length: u32,
    pub piece_count: u64,
    /// Base64 of the .torrent file.
    pub torrent: String,
    pub added: bool,
}

#[derive(Debug, Clone)]
struct FileEntry {
    relative: Vec<String>,
    length: u64,
    full_path: PathBuf,
}

pub fn create_torrent(
    request: &CreateTorrentRequest,
    downloads: &DownloadFolders,
) -> Result<CreatedTorrent, String> {
    let selected = downloads.resolve_entry(&request.path)?;
    let metadata = fs::metadata(&selected)
        .map_err(|err| format!("Stien kunne ikke læses: {err}"))?;

    let default_name = selected
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Stien har ikke et gyldigt navn.".to_owned())?;
    let name = request
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(default_name)
        .to_owned();
    if name.chars().any(|c| c.is_control() || c == '/' || c == '\\') {
        return Err("Navnet må ikke indeholde skråstreger eller kontroltegn.".to_owned());
    }

    let files = if metadata.is_file() {
        vec![FileEntry {
            relative: vec![name.clone()],
            length: metadata.len(),
            full_path: selected.clone(),
        }]
    } else if metadata.is_dir() {
        collect_files(&selected, request.ignore_dotfiles)?
    } else {
        return Err("Vælg en almindelig fil eller mappe.".to_owned());
    };

    if files.is_empty() {
        return Err("Der er ingen filer at pakke.".to_owned());
    }
    let total: u64 = files.iter().map(|file| file.length).sum();
    if total == 0 {
        return Err("Filerne er tomme.".to_owned());
    }

    let piece_length = match request.piece_length.filter(|value| *value > 0) {
        Some(value) => {
            if !value.is_power_of_two()
                || !(MIN_PIECE_LENGTH..=MAX_PIECE_LENGTH).contains(&value)
            {
                return Err(format!(
                    "Stykkestørrelsen skal være en potens af 2 mellem {} og {} bytes.",
                    MIN_PIECE_LENGTH, MAX_PIECE_LENGTH
                ));
            }
            value
        }
        None => auto_piece_length(total),
    };

    let pieces = hash_pieces(&files, piece_length as usize)?;
    let piece_count = (pieces.len() / 20) as u64;

    let mut info = Dict::new();
    info.put_str("name", name.as_bytes());
    info.put_int("piece length", piece_length as i64);
    info.put_bytes("pieces", &pieces);
    if request.private {
        info.put_int("private", 1);
    }
    if let Some(source) = request.source.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        info.put_str("source", source.as_bytes());
    }
    if metadata.is_file() {
        info.put_int("length", total as i64);
    } else {
        let mut list = Vec::new();
        for file in &files {
            let mut entry = Dict::new();
            entry.put_int("length", file.length as i64);
            let mut path_parts = file.relative.clone();
            path_parts.remove(0); // The first component is the torrent name.
            let parts = path_parts
                .iter()
                .map(|part| Value::Bytes(part.as_bytes().to_vec()))
                .collect();
            entry.put("path", Value::List(parts));
            list.push(Value::Dict(entry));
        }
        info.put("files", Value::List(list));
    }

    let info_value = Value::Dict(info.clone());
    let info_bytes = info_value.encode();
    let info_hash = hex(&Sha1::digest(&info_bytes));

    let mut root = Dict::new();
    let trackers: Vec<String> = request
        .trackers
        .iter()
        .map(|tracker| tracker.trim().to_owned())
        .filter(|tracker| !tracker.is_empty())
        .collect();
    if let Some(first) = trackers.first() {
        root.put_str("announce", first.as_bytes());
        let tiers = trackers
            .iter()
            .map(|tracker| Value::List(vec![Value::Bytes(tracker.as_bytes().to_vec())]))
            .collect();
        root.put("announce-list", Value::List(tiers));
    }
    let seeds: Vec<String> = request
        .web_seeds
        .iter()
        .map(|seed| seed.trim().to_owned())
        .filter(|seed| !seed.is_empty())
        .collect();
    if !seeds.is_empty() {
        root.put(
            "url-list",
            Value::List(
                seeds
                    .iter()
                    .map(|seed| Value::Bytes(seed.as_bytes().to_vec()))
                    .collect(),
            ),
        );
    }
    if let Some(comment) = request
        .comment
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        root.put_str("comment", comment.as_bytes());
    }
    root.put_str("created by", format!("NordTorrent {}", env!("CARGO_PKG_VERSION")).as_bytes());
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0);
    root.put_int("creation date", created);
    root.put("info", info_value);

    let torrent_bytes = Value::Dict(root).encode();

    Ok(CreatedTorrent {
        name,
        info_hash,
        size: total,
        piece_length,
        piece_count,
        torrent: base64(&torrent_bytes),
        added: false,
    })
}

/// Where the created torrent should be added so it seeds from the existing
/// files: the parent directory of the selected file or folder.
pub fn seeding_folder(
    request: &CreateTorrentRequest,
    downloads: &DownloadFolders,
) -> Result<PathBuf, String> {
    let selected = downloads.resolve_entry(&request.path)?;
    let metadata = fs::metadata(&selected)
        .map_err(|err| format!("Stien kunne ikke læses: {err}"))?;
    // For a folder the torrent paths are relative to the folder itself, so the
    // folder is the output root. For a single file the parent is.
    if metadata.is_dir() {
        return Ok(selected);
    }
    selected
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "Stien har ingen overmappe.".to_owned())
}

fn auto_piece_length(total: u64) -> u32 {
    let mut size = MIN_PIECE_LENGTH;
    while size < MAX_PIECE_LENGTH && total / size as u64 > TARGET_PIECES {
        size *= 2;
    }
    size
}

fn collect_files(directory: &Path, ignore_dotfiles: bool) -> Result<Vec<FileEntry>, String> {
    let root_name = directory
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Mappen har ikke et gyldigt navn.".to_owned())?
        .to_owned();
    let mut files = Vec::new();
    walk(directory, &root_name, ignore_dotfiles, &mut files)?;
    files.sort_by(|left, right| left.relative.cmp(&right.relative));
    Ok(files)
}

fn walk(
    directory: &Path,
    prefix: &str,
    ignore_dotfiles: bool,
    files: &mut Vec<FileEntry>,
) -> Result<(), String> {
    let entries = fs::read_dir(directory)
        .map_err(|err| format!("Kunne ikke læse {}: {err}", directory.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if ignore_dotfiles && name.starts_with('.') {
            continue;
        }
        let Ok(metadata) = entry.metadata() else { continue };
        let mut relative: Vec<String> = prefix.split('/').map(str::to_owned).collect();
        relative.push(name.to_owned());
        if metadata.is_dir() {
            let next = relative.join("/");
            walk(&path, &next, ignore_dotfiles, files)?;
        } else if metadata.is_file() {
            files.push(FileEntry {
                relative,
                length: metadata.len(),
                full_path: path,
            });
        }
    }
    Ok(())
}

fn hash_pieces(files: &[FileEntry], piece_length: usize) -> Result<Vec<u8>, String> {
    let mut pieces = Vec::new();
    let mut buffer = Vec::with_capacity(piece_length);
    for file in files {
        let mut handle = File::open(&file.full_path)
            .map_err(|err| format!("Kunne ikke åbne {}: {err}", file.full_path.display()))?;
        let mut chunk = vec![0u8; 1024 * 256];
        loop {
            let read = handle
                .read(&mut chunk)
                .map_err(|err| format!("Kunne ikke læse {}: {err}", file.full_path.display()))?;
            if read == 0 {
                break;
            }
            let mut offset = 0;
            while offset < read {
                let room = piece_length - buffer.len();
                let take = room.min(read - offset);
                buffer.extend_from_slice(&chunk[offset..offset + take]);
                offset += take;
                if buffer.len() == piece_length {
                    pieces.extend_from_slice(&Sha1::digest(&buffer));
                    buffer.clear();
                }
            }
        }
    }
    if !buffer.is_empty() {
        pieces.extend_from_slice(&Sha1::digest(&buffer));
    }
    Ok(pieces)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn base64(bytes: &[u8]) -> String {
    data_encoding::BASE64.encode(bytes)
}

/// Minimal bencode value used for the created torrent.
#[derive(Debug, Clone)]
enum Value {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Value>),
    Dict(Dict),
}

impl Value {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Value::Int(value) => {
                out.push(b'i');
                out.extend_from_slice(value.to_string().as_bytes());
                out.push(b'e');
            }
            Value::Bytes(bytes) => {
                out.extend_from_slice(bytes.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(bytes);
            }
            Value::List(items) => {
                out.push(b'l');
                for item in items {
                    item.write(out);
                }
                out.push(b'e');
            }
            Value::Dict(dict) => {
                out.push(b'd');
                let mut entries: Vec<&(String, Value)> = dict.entries.iter().collect();
                entries.sort_by(|left, right| left.0.cmp(&right.0));
                for (key, value) in entries {
                    Value::Bytes(key.as_bytes().to_vec()).write(out);
                    value.write(out);
                }
                out.push(b'e');
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Dict {
    entries: Vec<(String, Value)>,
}

impl Dict {
    fn new() -> Self {
        Self { entries: Vec::new() }
    }

    fn put(&mut self, key: &str, value: Value) {
        self.entries.push((key.to_owned(), value));
    }

    fn put_int(&mut self, key: &str, value: i64) {
        self.put(key, Value::Int(value));
    }

    fn put_str(&mut self, key: &str, value: &[u8]) {
        self.put(key, Value::Bytes(value.to_vec()));
    }

    fn put_bytes(&mut self, key: &str, value: &[u8]) {
        self.put(key, Value::Bytes(value.to_vec()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "nordtorrent-create-{name}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn picks_piece_sizes() {
        assert_eq!(auto_piece_length(1024), MIN_PIECE_LENGTH);
        assert_eq!(auto_piece_length(2000 * 1024 * 1024), 1024 * 1024);
        assert_eq!(auto_piece_length(500 * 1024 * 1024 * 1024), MAX_PIECE_LENGTH);
    }

    #[test]
    fn encodes_single_file_torrent() {
        let root = temp_dir("single");
        let file = root.join("movie.mkv");
        let mut handle = File::create(&file).unwrap();
        handle.write_all(b"0123456789abcdef").unwrap();
        drop(handle);

        let downloads = DownloadFolders::new(root.clone(), None);
        let created = create_torrent(
            &CreateTorrentRequest {
                path: "movie.mkv".to_owned(),
                name: None,
                piece_length: Some(16384),
                private: true,
                ignore_dotfiles: true,
                start_seeding: false,
                trackers: vec!["udp://tracker.example:80".to_owned()],
                web_seeds: vec![],
                comment: Some("hello".to_owned()),
                source: Some("test".to_owned()),
            },
            &downloads,
        )
        .unwrap();

        assert_eq!(created.name, "movie.mkv");
        assert_eq!(created.size, 16);
        assert_eq!(created.piece_count, 1);
        assert_eq!(created.info_hash.len(), 40);
        let bytes = data_encoding::BASE64.decode(created.torrent.as_bytes()).unwrap();
        assert!(bytes.starts_with(b"d"));
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("8:announce"));
        assert!(text.contains("7:privatei1e"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn creates_multi_file_torrent_and_skips_dotfiles() {
        let root = temp_dir("multi");
        let show = root.join("Show");
        fs::create_dir_all(show.join("Season 1")).unwrap();
        fs::write(show.join("Season 1").join("e01.mkv"), b"aaaaaaaa").unwrap();
        fs::write(show.join("Season 1").join("e02.mkv"), b"bbbbbbbb").unwrap();
        fs::write(show.join(".hidden"), b"nope").unwrap();

        let downloads = DownloadFolders::new(root.clone(), None);
        let created = create_torrent(
            &CreateTorrentRequest {
                path: "Show".to_owned(),
                name: None,
                piece_length: Some(16384),
                private: false,
                ignore_dotfiles: true,
                start_seeding: false,
                trackers: vec![],
                web_seeds: vec![],
                comment: None,
                source: None,
            },
            &downloads,
        )
        .unwrap();

        assert_eq!(created.size, 16);
        let bytes = data_encoding::BASE64.decode(created.torrent.as_bytes()).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("5:files"));
        assert!(text.contains("e01.mkv"));
        assert!(!text.contains(".hidden"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_bad_piece_length() {
        let root = temp_dir("bad");
        fs::write(root.join("a.bin"), b"x").unwrap();
        let downloads = DownloadFolders::new(root.clone(), None);
        let result = create_torrent(
            &CreateTorrentRequest {
                path: "a.bin".to_owned(),
                name: None,
                piece_length: Some(1000),
                private: false,
                ignore_dotfiles: false,
                start_seeding: false,
                trackers: vec![],
                web_seeds: vec![],
                comment: None,
                source: None,
            },
            &downloads,
        );
        assert!(result.is_err());
        let _ = fs::remove_dir_all(root);
    }
}
