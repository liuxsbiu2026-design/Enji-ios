//! Songs from NetEase kept on this device: the full song in the chosen
//! quality, its name, singers, album and cover written into the file, and
//! its lyrics beside it as an LRC (a translation as a second line at the
//! same moment), in a folder the library reads. NetEase gives only a
//! preview of a song for members to those who are not; such a song is not
//! downloaded. Which NetEase song each downloaded file is, is kept, so the
//! library knows it without searching.

use crate::{local, lyrics, store};
use enji_protocol::enji::Song;
use lofty::{
    config::WriteOptions,
    picture::{MimeType, Picture, PictureType},
    prelude::*,
    tag::Tag,
};
use ncm_api_rs::ApiClient;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

const MAX_COVER_BYTES: usize = 10 * 1024 * 1024;
const MAX_TRACK_BYTES: u64 = 1024 * 1024 * 1024;
const COVER_TIMEOUT: Duration = Duration::from_secs(15);
static PART_SEQ: AtomicU64 = AtomicU64::new(1);

/// Where downloads go: the Music folder's `Enji` on a computer, the
/// `Downloads` folder among the music the Files app shows on an iPhone,
/// the app's own folder on Android, Apple Watch and Apple TV.
pub fn dir() -> PathBuf {
    #[cfg(target_os = "ios")]
    {
        store::phone_music_dir().unwrap_or_else(store::dir).join("Downloads")
    }
    #[cfg(any(target_os = "android", target_os = "tvos", target_os = "watchos"))]
    {
        store::dir().join("Downloads")
    }
    #[cfg(not(any(target_os = "ios", target_os = "android", target_os = "tvos", target_os = "watchos")))]
    {
        dirs::audio_dir().map(|music| music.join("Enji")).unwrap_or_else(|| store::dir().join("Downloads"))
    }
}

/// Whether the file at `url` is one Enji downloaded: it is in the
/// downloads folder.
pub fn holds(url: &str) -> bool {
    static FOLDER_PREFIX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let folder = FOLDER_PREFIX.get_or_init(|| local::file_url(&dir()).trim_end_matches('/').to_string());
    if url.strip_prefix(folder.as_str()).is_some_and(|rest| rest.starts_with('/')) {
        return true;
    }
    store::relocate_file_url(url)
        .is_some_and(|relocated| relocated.strip_prefix(folder.as_str()).is_some_and(|rest| rest.starts_with('/')))
}

/// The NetEase song of a downloaded file: its id, album and first singer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Origin {
    pub id: i64,
    pub album: i64,
    pub artist: i64,
}

/// The NetEase songs of the downloaded files, by the files' URLs.
#[derive(Default)]
pub struct Index(HashMap<String, Origin>);

impl Index {
    pub fn load() -> Index {
        let value: Value = enji_kit::store::read("downloads.json");
        let read = |entry: &Value, key: &str| entry[key].as_i64().unwrap_or(0);
        let mut map = HashMap::new();
        let mut relocated = Vec::new();
        if let Some(entries) = value.as_object() {
            for (url, entry) in entries {
                let origin = Origin { id: read(entry, "id"), album: read(entry, "album"), artist: read(entry, "artist") };
                if origin.id <= 0 {
                    continue;
                }
                if let Some(new_url) = store::relocate_file_url(url) {
                    relocated.push((new_url, origin));
                } else {
                    map.insert(url.clone(), origin);
                }
            }
        }
        let changed = !relocated.is_empty();
        for (new_url, origin) in relocated {
            map.entry(new_url).or_insert(origin);
        }
        let index = Index(map);
        if changed {
            index.save();
        }
        index
    }

    fn save(&self) {
        #[cfg(not(test))]
        {
            let entries: serde_json::Map<String, Value> = self
                .0
                .iter()
                .map(|(url, origin)| (url.clone(), json!({ "id": origin.id, "album": origin.album, "artist": origin.artist })))
                .collect();
            enji_kit::store::write("downloads.json", &Value::Object(entries));
        }
    }

    pub fn insert(&mut self, url: String, origin: Origin) {
        self.0.insert(url, origin);
        self.save();
    }

    pub fn remove(&mut self, url: &str) -> bool {
        let removed = self.0.remove(url).is_some();
        if removed {
            self.save();
        }
        removed
    }

    pub fn get(&self, url: &str) -> Option<Origin> {
        self.0.get(url).copied()
    }

    pub fn contains(&self, url: &str) -> bool {
        self.0.contains_key(url)
    }

    /// Whether `url` is managed as an Enji download: either inside the current
    /// downloads folder or tracked in `downloads.json`.
    pub fn is_managed(&self, url: &str) -> bool {
        holds(url) || self.contains(url)
    }

    /// Fill NetEase song origins for unmatched downloaded tracks. Returns
    /// `true` if any track was updated.
    pub fn apply_origins(&self, tracks: &mut [local::Track]) -> bool {
        let mut changed = false;
        for track in tracks.iter_mut().filter(|track| track.netease_id <= 0) {
            if let Some(origin) = self.get(&track.url) {
                track.netease_id = origin.id;
                track.netease_album = origin.album;
                track.netease_artist = origin.artist;
                track.matched = "manual".into();
                changed = true;
            }
        }
        changed
    }
}

/// Remove a file, ignoring `NotFound`. On Windows, retries briefly on sharing
/// violations (`ERROR_SHARING_VIOLATION = 32` / `ERROR_ACCESS_DENIED = 5`) in
/// case a short-lived metadata/artwork/scan thread is still closing its handle.
fn remove_file_safely(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        for attempt in 0..10 {
            match fs::remove_file(path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) if attempt < 9 && matches!(e.raw_os_error(), Some(32) | Some(5)) => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Delete a downloaded audio file managed by Enji, its sibling `.lrc` file (if
/// present), and its entry in `downloads.json`. Refuses to delete existing
/// files outside Enji's downloads folder, while allowing stale missing entries
/// recorded in `downloads.json` to be cleared.
pub fn remove_download(index: &mut Index, url: &str) -> Result<(), String> {
    let relocated = store::relocate_file_url(url);
    let target = relocated.as_deref().unwrap_or(url);
    if holds(target) {
        let Some(path) = bern::files::file_path(target) else {
            return Err("无法解析本地文件路径".into());
        };
        let root = dir();
        if path.components().any(|c| matches!(c, Component::ParentDir)) || !path.starts_with(&root) {
            return Err("只能删除 Enji 下载目录中的文件".into());
        }
        if let (Ok(canon_root), Some(parent)) = (fs::canonicalize(&root), path.parent())
            && let Ok(canon_parent) = fs::canonicalize(parent)
            && !canon_parent.starts_with(&canon_root)
        {
            return Err("只能删除 Enji 下载目录中的文件".into());
        }
        remove_file_safely(&path).map_err(|e| format!("删除本地文件失败：{e}"))?;
        let lrc_path = path.with_extension("lrc");
        if lrc_path != path {
            let _ = remove_file_safely(&lrc_path);
        }
        index.remove(url);
        if target != url {
            index.remove(target);
        }
        return Ok(());
    }
    if index.contains(url) || (target != url && index.contains(target)) {
        let exists = bern::files::file_path(target).is_some_and(|path| path.exists());
        if !exists {
            index.remove(url);
            if target != url {
                index.remove(target);
            }
            return Ok(());
        }
        return Err("只能删除 Enji 下载目录中的文件".into());
    }
    Err("只能删除 Enji 下载的本地文件".into())
}

fn is_windows_reserved_stem(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name);
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Sanitize a remote format/extension tag from NetEase (`data["type"]`) so it
/// can never inject path separators, traversal sequences, or drive prefixes.
fn sanitize_extension(raw: &str) -> String {
    let ext = raw.trim().to_ascii_lowercase();
    if !ext.is_empty() && ext.len() <= 10 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        ext
    } else {
        "mp3".to_string()
    }
}

/// A file name for `song`: `Singers - Name`, without the characters file
/// systems refuse, not too long.
fn file_stem(song: &Song) -> String {
    // Singers NetEase lists as `A / B` read `A, B` in a name.
    let artists = song.artists.replace(" / ", ", ");
    let name = if artists.is_empty() { song.name.clone() } else { format!("{artists} - {}", song.name) };
    let clean: String = name
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() { '_' } else { c })
        .collect();
    let clean: String = clean.trim().trim_matches('.').chars().take(120).collect();
    let clean = clean.trim().trim_matches('.').to_string();
    if clean.is_empty() {
        song.id.to_string()
    } else if is_windows_reserved_stem(&clean) {
        format!("_{clean}")
    } else {
        clean
    }
}

/// `stem.extension` in `folder`, or `stem (2).extension` and so on when a
/// file of that name is there already.
fn free_path(folder: &Path, stem: &str, extension: &str) -> PathBuf {
    let first = folder.join(format!("{stem}.{extension}"));
    if !first.exists() {
        return first;
    }
    (2..)
        .map(|n| folder.join(format!("{stem} ({n}).{extension}")))
        .find(|path| !path.exists())
        .expect("a free name")
}

/// Lyrics as an LRC: each line at its moment, a translation as a second
/// line at the same moment.
fn lrc(lines: &[lyrics::Line]) -> String {
    let stamp = |time: f64| {
        let centis = (time.max(0.0) * 100.0).round() as i64;
        format!("[{:02}:{:02}.{:02}]", centis / 6000, centis / 100 % 60, centis % 100)
    };
    let mut text = String::new();
    for line in lines {
        text.push_str(&format!("{}{}\n", stamp(line.time), line.text));
        if let Some(translation) = line.translation.as_deref().filter(|t| !t.trim().is_empty()) {
            text.push_str(&format!("{}{}\n", stamp(line.time), translation));
        }
    }
    text
}

/// Write `song`'s name, singers, album and `cover` into the file at
/// `path`. A file lofty cannot tag keeps the music as it is.
fn tag(path: &Path, song: &Song, cover: Option<Vec<u8>>) {
    let Ok(mut file) = lofty::read_from_path(path) else { return };
    if file.primary_tag().is_none() {
        let kind = file.primary_tag_type();
        file.insert_tag(Tag::new(kind));
    }
    let Some(tag) = file.primary_tag_mut() else { return };
    tag.set_title(song.name.clone());
    tag.set_artist(song.artists.clone());
    if !song.album.is_empty() {
        tag.set_album(song.album.clone());
    }
    if let Some(data) = cover {
        let mime = if data.starts_with(&[0x89, b'P', b'N', b'G']) { MimeType::Png } else { MimeType::Jpeg };
        tag.push_picture(Picture::unchecked(data).pic_type(PictureType::CoverFront).mime_type(mime).build());
    }
    let _ = tag.save_to_path(path, WriteOptions::default());
}

/// Download `song` at `level` into the downloads folder, calling
/// `progress` with the part done as the music comes; the file's path, or
/// why it could not be downloaded.
pub async fn fetch(
    client: &ApiClient,
    http: &reqwest::Client,
    song: &Song,
    level: &str,
    progress: impl Fn(f64),
) -> Result<PathBuf, String> {
    let id = song.id.to_string();
    let response = crate::net::song_url(client, &song.name, &id, level).await?;
    let data = &response.body["data"][0];
    let url = data["url"]
        .as_str()
        .map(str::trim)
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .ok_or_else(|| format!("《{}》暂时不能下载", song.name))?;
    if !data["freeTrialInfo"].is_null() {
        return Err(format!("《{}》需要黑胶会员，只能试听，不能下载完整版", song.name));
    }
    let extension = sanitize_extension(data["type"].as_str().unwrap_or("mp3"));
    let lines = client
        .lyric_new(&enji_kit::query().param("id", &id))
        .await
        .map(|r| {
            lyrics::parse(r.body["lrc"]["lyric"].as_str().unwrap_or(""), r.body["tlyric"]["lyric"].as_str().unwrap_or(""))
        })
        .unwrap_or_default();
    let cover = if song.artwork.url.starts_with("https://") || song.artwork.url.starts_with("http://") {
        fetch_bounded_cover(http, &song.artwork.url).await
    } else {
        None
    };

    let folder = dir();
    fs::create_dir_all(&folder).map_err(|e| format!("建不了下载文件夹 {}：{e}", folder.display()))?;
    let stem = file_stem(song);
    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let partial = folder.join(format!(".{stem}.{}.{seq}.{extension}.part", std::process::id()));
    let mut response = http
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("下载《{}》失败：{e}", song.name))?;
    // NetEase says the size too, for a response that does not.
    let length = response.content_length().filter(|&n| n > 0).or(data["size"].as_u64()).unwrap_or(0);
    if length > MAX_TRACK_BYTES {
        return Err(format!("《{}》音频文件超过大小限制", song.name));
    }
    let mut file = fs::File::create(&partial).map_err(|e| format!("写不了 {}：{e}", partial.display()))?;
    let mut written = 0u64;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if written.saturating_add(chunk.len() as u64) > MAX_TRACK_BYTES {
                    drop(file);
                    let _ = fs::remove_file(&partial);
                    return Err(format!("《{}》音频文件超过大小限制", song.name));
                }
                if let Err(e) = file.write_all(&chunk) {
                    drop(file);
                    let _ = fs::remove_file(&partial);
                    return Err(format!("写不了 {}：{e}", partial.display()));
                }
                written += chunk.len() as u64;
                if length > 0 {
                    progress(written as f64 / length as f64);
                }
            }
            Ok(None) => break,
            Err(e) => {
                drop(file);
                let _ = fs::remove_file(&partial);
                return Err(format!("下载《{}》时中断：{e}", song.name));
            }
        }
    }
    drop(file);
    if length > 0 && written < length {
        let _ = fs::remove_file(&partial);
        return Err(format!("下载《{}》时中断", song.name));
    }
    let path = free_path(&folder, &stem, &extension);
    fs::rename(&partial, &path).map_err(|e| format!("存不了 {}：{e}", path.display()))?;
    // Tagged under its own name: lofty knows a file's kind by its extension.
    // AV3A has no lofty reader; its metadata lives in the library index.
    if extension != "av3a" {
        tag(&path, song, cover);
    }
    if !lines.is_empty() {
        let _ = fs::write(path.with_extension("lrc"), lrc(&lines));
    }
    Ok(path)
}

async fn fetch_bounded_cover(http: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
    let mut response = http.get(url).timeout(COVER_TIMEOUT).send().await.ok()?.error_for_status().ok()?;
    if response.content_length().is_some_and(|len| len > MAX_COVER_BYTES as u64) {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_COVER_BYTES.saturating_sub(bytes.len()) {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    (!bytes.is_empty()).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_extension_rejects_path_traversal_and_invalid_values() {
        assert_eq!(sanitize_extension("FLAC"), "flac");
        assert_eq!(sanitize_extension("av3a"), "av3a");
        assert_eq!(sanitize_extension(""), "mp3");
        assert_eq!(sanitize_extension("../evil"), "mp3");
        assert_eq!(sanitize_extension("mp3/../../x"), "mp3");
        assert_eq!(sanitize_extension("mp3\\..\\x"), "mp3");
        assert_eq!(sanitize_extension("mp3:ads"), "mp3");
    }

    #[test]
    fn file_stem_handles_reserved_names_and_truncated_trailing_dots() {
        let song = |name: &str, artists: &str| {
            crate::convert::song(&json!({ "id": 7, "name": name, "ar": [{ "name": artists }] }), 0, None)
        };
        assert_eq!(file_stem(&song("CON", "")), "_CON");
        assert_eq!(file_stem(&song("nul.txt", "")), "_nul.txt");
        let dotted = format!("{}.   {}", "a".repeat(119), "b".repeat(10));
        let stem = file_stem(&song(&dotted, ""));
        assert!(!stem.ends_with(['.', ' ']), "unexpected trailing char: {stem:?}");
    }

    #[test]
    fn lyrics_keep_their_translation_as_a_second_line() {
        let lines = lyrics::parse("[00:01.50]你好\n[01:02.25]再见\n", "[00:01.50]Hello\n");
        let text = lrc(&lines);
        assert_eq!(text, "[00:01.50]你好\n[00:01.50]Hello\n[01:02.25]再见\n");
        // Read back, it is the same lyrics.
        let again = lyrics::parse(&text, "");
        assert_eq!(again.len(), 2);
        assert_eq!(again[0].translation.as_deref(), Some("Hello"));
    }

    #[test]
    fn file_names_drop_what_file_systems_refuse() {
        let song = |name: &str, artists: &str| {
            crate::convert::song(&json!({ "id": 7, "name": name, "ar": [{ "name": artists }] }), 0, None)
        };
        assert_eq!(file_stem(&song("A/B: C?", "X")), "X - A_B_ C_");
        assert_eq!(file_stem(&song("", "")), "7");
    }

    #[test]
    fn remove_download_refuses_files_outside_downloads_dir() {
        let mut index = Index::default();
        let outside = local::file_url(&std::env::temp_dir().join("enji-outside.mp3"));
        assert!(remove_download(&mut index, &outside).is_err());
    }

    #[test]
    fn remove_download_clears_missing_tracked_download_outside_current_dir() {
        let mut index = Index::default();
        let missing = local::file_url(&std::env::temp_dir().join("enji-missing-tracked-download-nonexistent.flac"));
        index.0.insert(missing.clone(), Origin { id: 1, album: 2, artist: 3 });
        assert!(index.is_managed(&missing));
        assert!(remove_download(&mut index, &missing).is_ok());
        assert!(!index.contains(&missing));
    }
}
