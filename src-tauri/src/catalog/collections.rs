//! User collections: favourites and custom playlists (V0.3).
//!
//! All state lives in SQLite next to the library, so it survives restarts and
//! database migrations. Deleting a playlist only removes rows in
//! `playlists` / `playlist_tracks`; the `tracks` table (and therefore the music
//! files on disk) is never touched.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use super::db::now_secs;

// ------------------------------------------------------------------ favourites

pub fn favorite_ids(conn: &Connection) -> HashSet<i64> {
    let mut stmt = match conn.prepare("SELECT track_id FROM favorites") {
        Ok(s) => s,
        Err(_) => return HashSet::new(),
    };
    stmt.query_map([], |r| r.get::<_, i64>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

#[cfg(test)]
pub fn is_favorite(conn: &Connection, track_id: i64) -> bool {
    conn.query_row(
        "SELECT 1 FROM favorites WHERE track_id = ?1",
        [track_id],
        |_| Ok(true),
    )
    .unwrap_or(false)
}

pub fn set_favorite(conn: &Connection, track_id: i64, on: bool) -> Result<(), String> {
    if on {
        conn.execute(
            "INSERT OR IGNORE INTO favorites (track_id, added_at) VALUES (?1, ?2)",
            params![track_id, now_secs()],
        )
        .map_err(|e| e.to_string())?;
    } else {
        conn.execute("DELETE FROM favorites WHERE track_id = ?1", [track_id])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Returns the new state.
#[cfg(test)]
pub fn toggle_favorite(conn: &Connection, track_id: i64) -> Result<bool, String> {
    let now = is_favorite(conn, track_id);
    set_favorite(conn, track_id, !now)?;
    Ok(!now)
}

/// Favourite / un-favourite many songs in one transaction (one disk sync for a
/// selection of thousands).
#[cfg(test)]
pub fn set_favorites(conn: &Connection, ids: &[i64], on: bool) -> Result<usize, String> {
    if ids.is_empty() {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut changed = 0usize;
    {
        let mut stmt = tx
            .prepare(if on {
                "INSERT OR IGNORE INTO favorites (track_id, added_at) VALUES (?1, ?2)"
            } else {
                "DELETE FROM favorites WHERE track_id = ?1"
            })
            .map_err(|e| e.to_string())?;
        let now = now_secs();
        for id in ids {
            let rows = if on {
                stmt.execute(params![id, now])
            } else {
                stmt.execute([id])
            }
            .map_err(|e| e.to_string())?;
            changed += rows;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(changed)
}

// ------------------------------------------------------------------- playlists

#[derive(Clone, Debug, PartialEq)]
pub struct Playlist {
    pub id: i64,
    pub name: String,
    pub created_at: i64,
    pub track_count: usize,
}

pub fn list_playlists(conn: &Connection) -> Vec<Playlist> {
    let mut stmt = match conn.prepare(
        "SELECT p.id, p.name, p.created_at, COUNT(pt.track_id)
         FROM playlists p
         LEFT JOIN playlist_tracks pt ON pt.playlist_id = p.id
         GROUP BY p.id
         ORDER BY p.created_at, p.id",
    ) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    stmt.query_map([], |r| {
        Ok(Playlist {
            id: r.get(0)?,
            name: r.get(1)?,
            created_at: r.get(2)?,
            track_count: r.get::<_, i64>(3)? as usize,
        })
    })
    .map(|rows| rows.flatten().collect())
    .unwrap_or_default()
}

fn ensure_unique_name(conn: &Connection, name: &str, except: Option<i64>) -> Result<(), String> {
    let taken: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM playlists WHERE name = ?1 COLLATE NOCASE AND id IS NOT ?2)",
            params![name, except],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if taken {
        return Err(format!("已存在名为「{name}」的歌单"));
    }
    Ok(())
}

pub fn create_playlist(conn: &Connection, name: &str) -> Result<i64, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("歌单名称不能为空".to_string());
    }
    ensure_unique_name(conn, name, None)?;
    conn.execute(
        "INSERT INTO playlists (name, created_at) VALUES (?1, ?2)",
        params![name, now_secs()],
    )
    .map_err(|e| e.to_string())?;
    Ok(conn.last_insert_rowid())
}

pub fn rename_playlist(conn: &Connection, id: i64, name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("歌单名称不能为空".to_string());
    }
    ensure_unique_name(conn, name, Some(id))?;
    let changed = conn
        .execute(
            "UPDATE playlists SET name = ?1 WHERE id = ?2",
            params![name, id],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("歌单不存在或已被删除".to_string());
    }
    Ok(())
}

/// Deletes the playlist and its membership rows. Tracks and files stay.
pub fn delete_playlist(conn: &Connection, id: i64) -> Result<(), String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM playlist_tracks WHERE playlist_id = ?1", [id])
        .map_err(|e| e.to_string())?;
    let changed = tx
        .execute("DELETE FROM playlists WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err("歌单不存在或已被删除".to_string());
    }
    tx.commit().map_err(|e| e.to_string())
}

pub fn playlist_track_ids(conn: &Connection, playlist_id: i64) -> Vec<i64> {
    let mut stmt = match conn
        .prepare("SELECT track_id FROM playlist_tracks WHERE playlist_id = ?1 ORDER BY position")
    {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    stmt.query_map([playlist_id], |r| r.get::<_, i64>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

/// Adds a track at the end. Returns false when it was already in the playlist.
pub fn add_to_playlist(conn: &Connection, playlist_id: i64, track_id: i64) -> Result<bool, String> {
    let next_pos: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(position) + 1, 0) FROM playlist_tracks WHERE playlist_id = ?1",
            [playlist_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    let changed = conn
        .execute(
            "INSERT OR IGNORE INTO playlist_tracks (playlist_id, track_id, position, added_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![playlist_id, track_id, next_pos, now_secs()],
        )
        .map_err(|e| e.to_string())?;
    Ok(changed > 0)
}

/// Append many tracks in order, skipping those already in the playlist, in one
/// transaction. Returns how many were added.
#[cfg(test)]
pub fn add_many_to_playlist(
    conn: &Connection,
    playlist_id: i64,
    ids: &[i64],
) -> Result<usize, String> {
    if ids.is_empty() {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut next_pos: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(position) + 1, 0) FROM playlist_tracks WHERE playlist_id = ?1",
            [playlist_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    let now = now_secs();
    let mut added = 0usize;
    {
        let mut stmt = tx
            .prepare(
                "INSERT OR IGNORE INTO playlist_tracks (playlist_id, track_id, position, added_at)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(|e| e.to_string())?;
        for id in ids {
            let rows = stmt
                .execute(params![playlist_id, id, next_pos, now])
                .map_err(|e| e.to_string())?;
            if rows > 0 {
                added += 1;
                next_pos += 1;
            }
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(added)
}

pub fn remove_from_playlist(
    conn: &Connection,
    playlist_id: i64,
    track_id: i64,
) -> Result<(), String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2",
        params![playlist_id, track_id],
    )
    .map_err(|e| e.to_string())?;
    renumber(&tx, playlist_id)?;
    tx.commit().map_err(|e| e.to_string())
}

/// Moves the entry at `from` to index `to` (clamped), renumbering positions.
pub fn move_in_playlist(
    conn: &Connection,
    playlist_id: i64,
    from: usize,
    to: usize,
) -> Result<(), String> {
    let ids = playlist_track_ids(conn, playlist_id);
    if from >= ids.len() {
        return Ok(());
    }
    let to = to.min(ids.len().saturating_sub(1));
    if from == to {
        return Ok(());
    }
    let mut order = ids;
    let moved = order.remove(from);
    order.insert(to, moved);
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    for (pos, id) in order.iter().enumerate() {
        tx.execute(
            "UPDATE playlist_tracks SET position = ?1 WHERE playlist_id = ?2 AND track_id = ?3",
            params![pos as i64, playlist_id, id],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())
}

fn renumber(conn: &Connection, playlist_id: i64) -> Result<(), String> {
    let ids = playlist_track_ids(conn, playlist_id);
    for (pos, id) in ids.iter().enumerate() {
        conn.execute(
            "UPDATE playlist_tracks SET position = ?1 WHERE playlist_id = ?2 AND track_id = ?3",
            params![pos as i64, playlist_id, id],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ------------------------------------------------------------ M3U / M3U8 I/O

const MAX_M3U_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportPlaylistResult {
    pub playlist_id: i64,
    pub name: String,
    pub imported: usize,
    pub skipped: usize,
}

fn decode_m3u_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    let mut detector = chardetng::EncodingDetector::new();
    detector.feed(bytes, true);
    let encoding = detector.guess(None, true);
    let (decoded, _, _) = encoding.decode(bytes);
    decoded.into_owned()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

fn parse_m3u(bytes: &[u8]) -> (Option<String>, Vec<String>) {
    let text = decode_m3u_text(bytes);
    let mut playlist_name = None;
    let mut entries = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#PLAYLIST:") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() && playlist_name.is_none() {
                playlist_name = Some(trimmed.to_owned());
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        entries.push(line.to_owned());
    }
    (playlist_name, entries)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::RootDir) | Some(Component::Prefix(_))
                ) {
                    out.pop();
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn normalize_key(raw: &str) -> String {
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    let replaced = stripped.replace('/', "\\");
    normalize_lexical(Path::new(&replaced))
        .to_string_lossy()
        .to_lowercase()
}

fn parent_file_key(raw: &str) -> Option<(String, String)> {
    let normalized = raw.replace('\\', "/");
    let mut parts = normalized.rsplit('/').filter(|segment| !segment.is_empty());
    let file = parts.next()?.to_lowercase();
    let parent = parts.next()?.to_lowercase();
    Some((parent, file))
}

fn decode_entry_uri(entry: &str) -> String {
    if let Some(rest) = entry.strip_prefix("file:///") {
        percent_decode(rest)
    } else if let Some(rest) = entry.strip_prefix("file://") {
        percent_decode(rest)
    } else {
        entry.to_owned()
    }
}

fn resolve_entry_path(base_dir: &Path, decoded: &str) -> String {
    let os_like = decoded.replace('/', "\\");
    let path = Path::new(&os_like);
    let is_windows_abs = os_like.as_bytes().get(1) == Some(&b':') || os_like.starts_with(r"\\");
    if is_windows_abs || path.is_absolute() {
        normalize_key(&os_like)
    } else {
        let joined = base_dir.join(path);
        normalize_key(&joined.to_string_lossy())
    }
}

fn next_available_playlist_name(conn: &Connection, base: &str) -> Result<String, String> {
    let trimmed = base.trim();
    let base_name = if trimmed.is_empty() {
        "导入歌单"
    } else {
        trimmed
    };
    if ensure_unique_name(conn, base_name, None).is_ok() {
        return Ok(base_name.to_owned());
    }
    for n in 2..=999 {
        let candidate = format!("{base_name} ({n})");
        if ensure_unique_name(conn, &candidate, None).is_ok() {
            return Ok(candidate);
        }
    }
    Err("无法生成唯一歌单名称".into())
}

/// Imports an M3U/M3U8 playlist file by matching entries against existing library tracks.
/// Never modifies audio files or the playlist file on disk.
pub fn import_m3u(conn: &Connection, file_path: &Path) -> Result<ImportPlaylistResult, String> {
    let meta = std::fs::symlink_metadata(file_path).map_err(|_| "无法读取歌单文件".to_string())?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err("请选择有效的 M3U 或 M3U8 文件".into());
    }
    if meta.len() as usize > MAX_M3U_BYTES {
        return Err("歌单文件过大（上限 8 MB）".into());
    }
    let bytes = std::fs::read(file_path).map_err(|_| "读取歌单文件失败".to_string())?;
    let (directive_name, entries) = parse_m3u(&bytes);
    if entries.is_empty() {
        return Err("歌单文件中没有有效歌曲条目".into());
    }

    let mut exact_index: HashMap<String, i64> = HashMap::new();
    let mut fallback_index: HashMap<(String, String), Option<i64>> = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, path FROM tracks")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (id, path) = row.map_err(|e| e.to_string())?;
            exact_index.insert(normalize_key(&path), id);
            if let Some(key) = parent_file_key(&path) {
                fallback_index
                    .entry(key)
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(id));
            }
        }
    }

    let base_dir = file_path.parent().unwrap_or_else(|| Path::new(""));
    let mut matched = Vec::new();
    let mut seen = HashSet::new();
    let mut skipped = 0usize;
    for entry in &entries {
        let decoded = decode_entry_uri(entry);
        let resolved = resolve_entry_path(base_dir, &decoded);
        let found = exact_index.get(&resolved).copied().or_else(|| {
            parent_file_key(&decoded).and_then(|key| fallback_index.get(&key).copied().flatten())
        });
        if let Some(id) = found {
            if seen.insert(id) {
                matched.push(id);
            }
        } else {
            skipped += 1;
        }
    }
    if matched.is_empty() {
        return Err("歌单文件中没有匹配到音乐库内的歌曲".into());
    }

    let raw_name = directive_name.unwrap_or_else(|| {
        file_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("导入歌单")
            .to_owned()
    });
    let name = next_available_playlist_name(conn, &raw_name)?;
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let now = now_secs();
    tx.execute(
        "INSERT INTO playlists (name, created_at) VALUES (?1, ?2)",
        params![&name, now],
    )
    .map_err(|e| e.to_string())?;
    let playlist_id = tx.last_insert_rowid();
    let mut imported = 0usize;
    {
        let mut stmt = tx
            .prepare(
                "INSERT OR IGNORE INTO playlist_tracks (playlist_id, track_id, position, added_at)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(|e| e.to_string())?;
        for (pos, id) in matched.iter().enumerate() {
            let rows = stmt
                .execute(params![playlist_id, id, pos as i64, now])
                .map_err(|e| e.to_string())?;
            imported += rows;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(ImportPlaylistResult {
        playlist_id,
        name,
        imported,
        skipped,
    })
}

fn format_export_path(dest_dir: &Path, track_path: &str) -> String {
    let dest_key = normalize_key(&dest_dir.to_string_lossy());
    let track_key = normalize_key(track_path);
    let prefix = if dest_key.ends_with('\\') {
        dest_key.clone()
    } else {
        format!("{dest_key}\\")
    };
    if !dest_key.is_empty() && track_key.starts_with(&prefix) {
        let raw_clean = track_path.strip_prefix(r"\\?\").unwrap_or(track_path);
        let normalized_raw = normalize_lexical(Path::new(&raw_clean.replace('/', "\\")));
        let normalized_dest = normalize_lexical(dest_dir);
        let dest_count = normalized_dest.components().count();
        let rel: Vec<String> = normalized_raw
            .components()
            .skip(dest_count)
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        if !rel.is_empty() {
            return rel.join("/");
        }
    }
    track_path.to_owned()
}

pub fn playlist_name(conn: &Connection, playlist_id: i64) -> Result<String, String> {
    conn.query_row(
        "SELECT name FROM playlists WHERE id = ?1",
        [playlist_id],
        |r| r.get::<_, String>(0),
    )
    .map_err(|_| "歌单不存在或已被删除".to_string())
}

/// Exports a playlist as UTF-8 M3U8. Uses relative `/` paths when exporting inside the same
/// directory tree as the tracks, otherwise writes the track's full path.
pub fn export_m3u8(conn: &Connection, playlist_id: i64, dest_path: &Path) -> Result<usize, String> {
    let name = playlist_name(conn, playlist_id)?;
    let mut stmt = conn
        .prepare(
            "SELECT t.path, t.title, t.artist, t.duration_ms
             FROM playlist_tracks pt
             JOIN tracks t ON t.id = pt.track_id
             WHERE pt.playlist_id = ?1
             ORDER BY pt.position",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([playlist_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? as u64,
            ))
        })
        .map_err(|e| e.to_string())?;

    let mut content = String::from("#EXTM3U\n");
    content.push_str(&format!("#PLAYLIST:{}\n", name.replace(['\r', '\n'], " ")));
    let dest_dir = dest_path.parent().unwrap_or_else(|| Path::new(""));
    let mut count = 0usize;
    for row in rows {
        let (path, title, artist, duration_ms) = row.map_err(|e| e.to_string())?;
        let secs = (duration_ms / 1000) as i64;
        let display = if artist.trim().is_empty() {
            title.replace(['\r', '\n'], " ")
        } else {
            format!(
                "{} - {}",
                artist.replace(['\r', '\n'], " "),
                title.replace(['\r', '\n'], " ")
            )
        };
        content.push_str(&format!("#EXTINF:{secs},{display}\n"));
        content.push_str(&format_export_path(dest_dir, &path));
        content.push('\n');
        count += 1;
    }

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = dest_dir.join(format!(
        ".musicmine-m3u8-{}-{unique}.tmp",
        std::process::id()
    ));
    std::fs::write(&temp, content.as_bytes()).map_err(|_| "写入歌单文件失败".to_string())?;
    if std::fs::rename(&temp, dest_path).is_err() {
        let _ = std::fs::remove_file(&temp);
        return Err("保存歌单文件失败".into());
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::super::db;
    use super::super::library::{AlbumSource, Track};
    use super::*;

    fn seed_tracks(conn: &Connection, count: i64) -> Vec<i64> {
        let mut ids = Vec::new();
        for i in 0..count {
            let t = Track {
                id: 0,
                path: format!("C:\\Music\\{i}.flac"),
                title: format!("Song {i}"),
                artist: "Artist".into(),
                album: "Album".into(),
                album_artist: String::new(),
                genre: "Pop".into(),
                year: None,
                track_number: Some(i as u32 + 1),
                disc_number: None,
                duration_ms: 1000,
                album_source: AlbumSource::Tag,
                added_at: 0,
            };
            db::upsert_tracks(conn, &[t]).unwrap();
            ids.push(conn.last_insert_rowid());
        }
        ids
    }

    #[test]
    fn favorites_toggle_and_persist() {
        let conn = db::open_in_memory();
        let ids = seed_tracks(&conn, 3);
        assert!(!is_favorite(&conn, ids[0]));
        assert!(toggle_favorite(&conn, ids[0]).unwrap());
        assert!(is_favorite(&conn, ids[0]));
        assert_eq!(favorite_ids(&conn).len(), 1);
        assert!(!toggle_favorite(&conn, ids[0]).unwrap());
        assert!(favorite_ids(&conn).is_empty());

        set_favorite(&conn, ids[1], true).unwrap();
        set_favorite(&conn, ids[1], true).unwrap(); // idempotent
        assert_eq!(favorite_ids(&conn).len(), 1);
    }

    #[test]
    fn playlist_crud_and_order() {
        let conn = db::open_in_memory();
        let ids = seed_tracks(&conn, 4);
        let pl = create_playlist(&conn, "  夜晚  ").unwrap();
        assert_eq!(list_playlists(&conn)[0].name, "夜晚");

        for id in &ids[0..3] {
            assert!(add_to_playlist(&conn, pl, *id).unwrap());
        }
        // Adding twice does not duplicate.
        assert!(!add_to_playlist(&conn, pl, ids[0]).unwrap());
        assert_eq!(playlist_track_ids(&conn, pl), ids[0..3].to_vec());

        move_in_playlist(&conn, pl, 0, 2).unwrap();
        assert_eq!(playlist_track_ids(&conn, pl), vec![ids[1], ids[2], ids[0]]);

        remove_from_playlist(&conn, pl, ids[2]).unwrap();
        assert_eq!(playlist_track_ids(&conn, pl), vec![ids[1], ids[0]]);

        rename_playlist(&conn, pl, "新しい名前 🎵").unwrap();
        assert_eq!(list_playlists(&conn)[0].name, "新しい名前 🎵");
        assert_eq!(list_playlists(&conn)[0].track_count, 2);

        delete_playlist(&conn, pl).unwrap();
        assert!(list_playlists(&conn).is_empty());
        assert!(playlist_track_ids(&conn, pl).is_empty());
        // The library itself is untouched.
        assert_eq!(db::load_tracks(&conn).unwrap().len(), 4);
    }

    #[test]
    fn deleting_a_track_removes_it_from_collections() {
        let conn = db::open_in_memory();
        let ids = seed_tracks(&conn, 2);
        let pl = create_playlist(&conn, "P").unwrap();
        add_to_playlist(&conn, pl, ids[0]).unwrap();
        set_favorite(&conn, ids[0], true).unwrap();

        db::remove_folder(&conn, "C:\\Music").unwrap();
        assert_eq!(db::load_tracks(&conn).unwrap().len(), 0);
        assert!(playlist_track_ids(&conn, pl).is_empty());
        assert!(favorite_ids(&conn).is_empty());
    }

    #[test]
    fn batch_favourites_and_playlist_append() {
        let conn = db::open_in_memory();
        let ids = seed_tracks(&conn, 4);
        let added = set_favorites(&conn, &ids[0..3], true).unwrap();
        assert_eq!(added, 3);
        assert_eq!(favorite_ids(&conn).len(), 3);
        // Re-favouriting already-favourited rows changes nothing.
        assert_eq!(set_favorites(&conn, &ids[0..3], true).unwrap(), 0);
        assert_eq!(set_favorites(&conn, &ids[0..2], false).unwrap(), 2);
        assert_eq!(favorite_ids(&conn), [ids[2]].into_iter().collect());

        let pl = create_playlist(&conn, "批量").unwrap();
        assert_eq!(add_many_to_playlist(&conn, pl, &ids).unwrap(), 4);
        assert_eq!(
            add_many_to_playlist(&conn, pl, &ids[1..3]).unwrap(),
            0,
            "already in playlist"
        );
        assert_eq!(playlist_track_ids(&conn, pl), ids);
    }

    #[test]
    fn duplicate_names_and_missing_playlists_report_errors() {
        let conn = db::open_in_memory();
        let ids = seed_tracks(&conn, 2);
        let local = create_playlist(&conn, "本地").unwrap();
        let other = create_playlist(&conn, "Night").unwrap();
        assert!(create_playlist(&conn, " 本地 ").is_err());
        assert!(create_playlist(&conn, "night").is_err());
        assert!(rename_playlist(&conn, other, "本地").is_err());
        rename_playlist(&conn, other, "NIGHT").unwrap();
        add_to_playlist(&conn, local, ids[0]).unwrap();

        delete_playlist(&conn, local).unwrap();
        assert_eq!(list_playlists(&conn).len(), 1);
        assert!(delete_playlist(&conn, local).is_err());
        assert!(rename_playlist(&conn, local, "x").is_err());
        assert_eq!(db::load_tracks(&conn).unwrap().len(), 2);
        assert!(create_playlist(&conn, "本地").is_ok());
    }

    #[test]
    fn deleted_playlist_stays_deleted_after_reopening_the_database() {
        let path = std::env::temp_dir().join(format!(
            "music-mine-playlist-delete-{}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let conn = db::open(&path).unwrap();
            let ids = seed_tracks(&conn, 1);
            let pl = create_playlist(&conn, "本地").unwrap();
            add_to_playlist(&conn, pl, ids[0]).unwrap();
            delete_playlist(&conn, pl).unwrap();
        }
        let conn = db::open(&path).unwrap();
        assert!(list_playlists(&conn).is_empty());
        assert_eq!(db::load_tracks(&conn).unwrap().len(), 1);
        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn empty_playlist_names_are_rejected() {
        let conn = db::open_in_memory();
        assert!(create_playlist(&conn, "   ").is_err());
        let pl = create_playlist(&conn, "ok").unwrap();
        assert!(rename_playlist(&conn, pl, "").is_err());
        assert_eq!(list_playlists(&conn)[0].name, "ok");
    }

    #[test]
    fn m3u8_export_and_import_roundtrip_handles_relative_and_cross_device_paths() {
        let dir = std::env::temp_dir().join(format!("mm-m3u8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let conn = db::open_in_memory();
        let make = |rel: &str, title: &str, artist: &str| Track {
            id: 0,
            path: dir.join(rel).to_string_lossy().into_owned(),
            title: title.into(),
            artist: artist.into(),
            album: "专辑".into(),
            album_artist: String::new(),
            genre: String::new(),
            year: None,
            track_number: None,
            disc_number: None,
            duration_ms: 215_000,
            album_source: AlbumSource::Tag,
            added_at: 0,
        };
        db::upsert_tracks(
            &conn,
            &[
                make(r"周杰伦\晴天.flac", "晴天", "周杰伦"),
                make(r"陈奕迅\十年.mp3", "十年", "陈奕迅"),
            ],
        )
        .unwrap();
        let tracks = db::load_tracks(&conn).unwrap();
        let jay_id = tracks.iter().find(|t| t.title == "晴天").unwrap().id;
        let eason_id = tracks.iter().find(|t| t.title == "十年").unwrap().id;

        let pl = create_playlist(&conn, "华语精选").unwrap();
        add_many_to_playlist(&conn, pl, &[jay_id, eason_id]).unwrap();

        let exported = dir.join("华语精选.m3u8");
        assert_eq!(export_m3u8(&conn, pl, &exported).unwrap(), 2);
        let text = std::fs::read_to_string(&exported).unwrap();
        assert!(text.starts_with("#EXTM3U\n#PLAYLIST:华语精选\n"));
        assert!(text.contains("周杰伦/晴天.flac"));
        assert!(text.contains("陈奕迅/十年.mp3"));

        // Re-importing the exported file auto-deduplicates the playlist name and keeps order.
        let imported = import_m3u(&conn, &exported).unwrap();
        assert_eq!(imported.name, "华语精选 (2)");
        assert_eq!(imported.imported, 2);
        assert_eq!(imported.skipped, 0);
        assert_eq!(
            playlist_track_ids(&conn, imported.playlist_id),
            vec![jay_id, eason_id]
        );

        // Cross-device Android-style paths (including percent-encoded file:// URI) with UTF-8 BOM.
        let phone_m3u = dir.join("手机歌单.m3u8");
        let bom_content = "\u{FEFF}#EXTM3U\r\n#EXTINF:215,陈奕迅 - 十年\r\n/storage/emulated/0/Music/陈奕迅/十年.mp3\r\nfile:///storage/emulated/0/Music/%E5%91%A8%E6%9D%B0%E4%BC%A6/%E6%99%B4%E5%A4%A9.flac\r\n/storage/emulated/0/Music/不存在/缺歌.flac\r\n";
        std::fs::write(&phone_m3u, bom_content.as_bytes()).unwrap();
        let phone_res = import_m3u(&conn, &phone_m3u).unwrap();
        assert_eq!(phone_res.name, "手机歌单");
        assert_eq!(phone_res.imported, 2);
        assert_eq!(phone_res.skipped, 1);
        assert_eq!(
            playlist_track_ids(&conn, phone_res.playlist_id),
            vec![eason_id, jay_id]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
