use crate::catalog::{collections, metadata, *};
use crate::{execute, Action, PlayerSnapshot, Shared};
use base64::Engine;
use metadata::{read_audio_info, AudioInfo};
use std::sync::{atomic::Ordering, Arc};
type State<'a> = tauri::State<'a, Arc<Catalog>>;
#[tauri::command]
pub async fn metadata_set_enrichment_ignored(
    track_id: i64,
    ignored: bool,
    state: State<'_>,
) -> Result<(), String> {
    let catalog = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        enrichment::set_ignored(&catalog, track_id, ignored)
    })
    .await
    .map_err(|_| "METADATA_WORKER".to_string())?
}
#[tauri::command]
pub async fn metadata_track_statuses(
    track_ids: Vec<i64>,
    state: State<'_>,
) -> Result<Vec<enrichment::MetadataStatus>, String> {
    let catalog = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || enrichment::track_statuses(&catalog, &track_ids))
        .await
        .map_err(|_| "METADATA_WORKER".to_string())?
}
#[tauri::command]
pub async fn metadata_search_candidates(
    track_id: i64,
    title_query: Option<String>,
    artist_query: Option<String>,
    force_refresh: Option<bool>,
    state: State<'_>,
) -> Result<enrichment::EnrichmentCandidates, String> {
    let catalog = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        enrichment::search(
            &catalog,
            track_id,
            title_query,
            artist_query,
            force_refresh.unwrap_or(false),
        )
    })
    .await
    .map_err(|_| "METADATA_WORKER".to_string())?
}
#[tauri::command]
pub async fn metadata_apply_enrichment(
    payload: enrichment::ApplyEnrichmentRequest,
    state: State<'_>,
    covers: tauri::State<'_, Arc<crate::artwork::covers::Store>>,
    player: tauri::State<'_, Shared>,
) -> Result<library::Track, String> {
    let catalog = state.inner().clone();
    let covers = covers.inner().clone();
    let player = player.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let track = enrichment::apply(&catalog, payload)?;
        covers.invalidate_track(track.id, std::path::Path::new(&track.path));
        // The write already succeeded. Player refresh is best effort and must not report a
        // failed write or restart playback. The frontend fetches the authoritative snapshot.
        if let Ok(mut controller) = player.lock() {
            let _ = controller.execute(Action::RefreshMetadata(queue_track(track.clone())));
        }
        Ok(track)
    })
    .await
    .map_err(|_| "METADATA_WORKER".to_string())?
}
#[tauri::command]
pub async fn metadata_restore_file_tags(
    track_id: i64,
    state: State<'_>,
    covers: tauri::State<'_, Arc<crate::artwork::covers::Store>>,
    player: tauri::State<'_, Shared>,
) -> Result<library::Track, String> {
    let catalog = state.inner().clone();
    let covers = covers.inner().clone();
    let player = player.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let track = enrichment::restore_file_tags(&catalog, track_id)?;
        covers.invalidate_track(track.id, std::path::Path::new(&track.path));
        if let Ok(mut controller) = player.lock() {
            let _ = controller.execute(Action::RefreshMetadata(queue_track(track.clone())));
        }
        Ok(track)
    })
    .await
    .map_err(|_| "METADATA_WORKER".to_string())?
}
async fn work<T: Send + 'static>(
    catalog: Arc<Catalog>,
    f: impl FnOnce(&Catalog) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(move || {
        f(&catalog).map_err(|e| crate::infrastructure::logging::redact_paths(&e))
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn library_query(query: Query, state: State<'_>) -> Result<Page, String> {
    work(state.inner().clone(), move |s| s.query(query)).await
}
#[tauri::command]
pub async fn library_summary(state: State<'_>) -> Result<Summary, String> {
    work(state.inner().clone(), |s| s.summary()).await
}
/// Removes catalog rows only; no filesystem mutation is performed.
#[tauri::command]
pub async fn library_remove_folder(path: String, state: State<'_>) -> Result<(), String> {
    work(state.inner().clone(), move |s| remove_folder(s, &path)).await
}
fn remove_folder(s: &Catalog, path: &str) -> Result<(), String> {
    let _guard = s.operation.lock().map_err(|e| e.to_string())?;
    let conn = s.connection()?;
    if !db::load_folders(&conn)?.iter().any(|folder| folder == path) {
        return Err("音乐文件夹不存在".into());
    }
    db::remove_folder(&conn, path)
}
#[tauri::command]
pub fn library_progress(state: State<'_>) -> Progress {
    state.progress.lock().unwrap().clone()
}
#[tauri::command]
pub fn library_cancel(state: State<'_>) {
    state.cancel.store(true, Ordering::Relaxed);
}
#[tauri::command]
pub async fn library_scan(
    state: State<'_>,
    covers: tauri::State<'_, Arc<crate::artwork::covers::Store>>,
    logs: tauri::State<'_, Arc<crate::infrastructure::logging::LogBuffer>>,
) -> Result<(), String> {
    let folder = tauri::async_runtime::spawn_blocking(|| rfd::FileDialog::new().pick_folder())
        .await
        .map_err(|e| e.to_string())?;
    let Some(folder) = folder else {
        return Ok(());
    };
    let catalog = state.inner().clone();
    let covers = covers.inner().clone();
    {
        let mut p = catalog.progress.lock().unwrap();
        if p.running {
            return Err("扫描已经在进行".into());
        }
        *p = Progress {
            running: true,
            ..Default::default()
        };
    }
    catalog.cancel.store(false, Ordering::Relaxed);
    covers.clear_memory();
    let logs = logs.inner().clone();
    logs.push("[scan] started");
    tauri::async_runtime::spawn_blocking(move || {
        let result = catalog.scan(folder);
        let summary = {
            let mut p = catalog.progress.lock().unwrap();
            p.running = false;
            if let Err(e) = result {
                p.errors.push(e);
            }
            format!(
                "[scan] finished visited={} imported={} cancelled={} errors={}",
                p.visited,
                p.imported,
                p.cancelled,
                p.errors.len()
            )
        };
        logs.push(summary);
    });
    Ok(())
}
#[tauri::command]
pub async fn library_track(
    id: i64,
    state: State<'_>,
) -> Result<crate::catalog::library::Track, String> {
    work(state.inner().clone(), move |s| s.track(id)).await
}
#[tauri::command]
pub async fn library_track_by_path(
    path: String,
    state: State<'_>,
) -> Result<Option<crate::catalog::library::Track>, String> {
    work(state.inner().clone(), move |s| s.track_by_path(&path)).await
}
/// Read-only file inspection; no library schema changes or audio engine work.
#[tauri::command]
pub async fn library_audio_info(id: i64, state: State<'_>) -> Result<AudioInfo, String> {
    work(state.inner().clone(), move |s| catalog_audio_info(s, id)).await
}
fn catalog_audio_info(s: &Catalog, id: i64) -> Result<AudioInfo, String> {
    let track = s.track(id)?;
    read_audio_info(std::path::Path::new(&track.path))
}
#[cfg(test)]
mod audio_info_tests {
    use super::*;
    #[test]
    fn reads_real_properties_without_changing_fixture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.wav");
        let before = std::fs::read(&path).unwrap();
        let info = read_audio_info(&path).unwrap();
        assert_eq!(info.format, "WAV");
        let rate = u32::from_le_bytes(before[24..28].try_into().unwrap());
        let channels = u16::from_le_bytes(before[22..24].try_into().unwrap());
        assert_eq!(info.sample_rate, Some(rate));
        assert_eq!(info.channels, Some(channels as u8));
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(
            json["bit_depth"],
            u16::from_le_bytes(before[34..36].try_into().unwrap())
        );
        assert_eq!(json["file_size"], before.len() as u64);
        assert!(!json.as_object().unwrap().contains_key("play_count"));
        assert_eq!(json.as_object().unwrap().len(), 6);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(read_audio_info(&path.with_extension("missing")).is_err());
    }

    #[test]
    fn audio_info_returns_only_file_specs_and_validates_library_ids() {
        let dir = std::env::temp_dir().join(format!("mm-audio-info-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = Catalog::new(dir.join("library.db"));
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.flac");
        let track = metadata::read_track(&path, 0).unwrap();
        db::upsert_tracks(&s.connection().unwrap(), &[track]).unwrap();
        let track = s.query(Query::default()).unwrap().tracks.remove(0);
        s.record_listen(&track.path).unwrap();
        s.record_listen(&track.path).unwrap();
        let reopened = Catalog::new(s.path.clone());
        let info = catalog_audio_info(&reopened, track.id).unwrap();
        assert!(!serde_json::to_value(&info)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("play_count"));
        assert_eq!(info.bit_depth, Some(24));
        assert_eq!(info.file_size, Some(std::fs::metadata(path).unwrap().len()));
        assert!(catalog_audio_info(&s, -1).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
#[tauri::command]
pub async fn library_cover(id: i64, state: State<'_>) -> Result<Option<String>, String> {
    work(state.inner().clone(), move |s| {
        let t = s.track(id)?;
        Ok(
            metadata::read_cover(std::path::Path::new(&t.path)).and_then(|bytes| {
                let mime = if bytes.starts_with(b"\x89PNG") {
                    "image/png"
                } else if bytes.starts_with(b"\xff\xd8") {
                    "image/jpeg"
                } else {
                    return None;
                };
                if bytes.len() > 8 * 1024 * 1024 {
                    return None;
                }
                Some(format!(
                    "data:{mime};base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                ))
            }),
        )
    })
    .await
}
#[tauri::command]
pub async fn library_thumb(
    id: i64,
    edge: u32,
    state: State<'_>,
    covers: tauri::State<'_, Arc<crate::artwork::covers::Store>>,
) -> Result<Option<String>, String> {
    let catalog = state.inner().clone();
    let covers = covers.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(track) = catalog.track_present(id)? else {
            return Ok(None);
        };
        covers
            .for_track(track.id, std::path::Path::new(&track.path), edge)
            .map_err(|e| e.code().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn library_queue_thumb(
    path: String,
    edge: u32,
    state: State<'_>,
    covers: tauri::State<'_, Arc<crate::artwork::covers::Store>>,
) -> Result<Option<String>, String> {
    let catalog = state.inner().clone();
    let covers = covers.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(track) = catalog.track_by_path(&path)? else {
            return Err("cover-not-in-library".to_string());
        };
        covers
            .for_track(track.id, std::path::Path::new(&track.path), edge)
            .map_err(|e| e.code().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
/// Cover cache counters for diagnostics. Counts and durations only, no paths or image data.
#[tauri::command]
pub fn library_cover_stats(
    covers: tauri::State<'_, Arc<crate::artwork::covers::Store>>,
) -> serde_json::Value {
    covers.stats.snapshot()
}
#[tauri::command]
pub async fn library_play(
    id: i64,
    state: State<'_>,
    player: tauri::State<'_, Shared>,
) -> Result<PlayerSnapshot, String> {
    let track = work(state.inner().clone(), move |s| s.track(id)).await?;
    execute(player.inner().clone(), Action::Start(track.path.into())).await
}
#[tauri::command]
pub async fn library_queue(
    action: String,
    id: Option<i64>,
    path: Option<String>,
    state: State<'_>,
    player: tauri::State<'_, Shared>,
) -> Result<PlayerSnapshot, String> {
    let action = match action.as_str() {
        "next" => Action::Next,
        "previous" => Action::Previous,
        "clear" => Action::ClearUpcoming,
        "remove" => Action::Remove(path.ok_or("缺少歌曲路径")?),
        "add" | "play_next" => {
            let t = work(state.inner().clone(), move |s| {
                s.track(id.ok_or("缺少歌曲 ID")?)
            })
            .await?;
            let track = queue_track(t);
            if action == "play_next" {
                Action::PlayNext(track)
            } else {
                Action::Enqueue(track)
            }
        }
        _ => return Err("不支持的队列操作".into()),
    };
    execute(player.inner().clone(), action).await
}
fn queue_track(t: crate::catalog::library::Track) -> crate::playback::controller::Track {
    crate::playback::controller::Track {
        path: t.path,
        title: t.title,
        artist: t.artist,
        album: t.album,
        duration_ms: t.duration_ms,
    }
}
/// Plays (replacing the queue) or appends a list of library tracks, e.g. an album or playlist.
#[tauri::command]
pub async fn library_queue_tracks(
    ids: Vec<i64>,
    replace: bool,
    state: State<'_>,
    player: tauri::State<'_, Shared>,
) -> Result<PlayerSnapshot, String> {
    if ids.len() > 20_000 {
        return Err("一次加入的歌曲过多".into());
    }
    let tracks = work(state.inner().clone(), move |s| s.tracks_by_ids(&ids)).await?;
    if tracks.is_empty() {
        return Err("没有可播放的歌曲".into());
    }
    let tracks = tracks.into_iter().map(queue_track).collect();
    let action = if replace {
        Action::Replace(tracks)
    } else {
        Action::EnqueueMany(tracks)
    };
    execute(player.inner().clone(), action).await
}
#[tauri::command]
pub async fn library_favorite(id: i64, on: bool, state: State<'_>) -> Result<(), String> {
    work(state.inner().clone(), move |s| {
        let _guard = s.operation.lock().map_err(|e| e.to_string())?;
        collections::set_favorite(&s.connection()?, id, on)
    })
    .await
}
#[tauri::command]
pub async fn library_playlist(
    name: Option<String>,
    playlist_id: Option<i64>,
    track_id: Option<i64>,
    state: State<'_>,
) -> Result<Option<i64>, String> {
    work(state.inner().clone(), move |s| {
        let _guard = s.operation.lock().map_err(|e| e.to_string())?;
        let conn = s.connection()?;
        if let Some(name) = name {
            return collections::create_playlist(&conn, &name).map(Some);
        } else if let (Some(p), Some(t)) = (playlist_id, track_id) {
            collections::add_to_playlist(&conn, p, t)?;
        } else {
            return Err("请选择歌单和歌曲".into());
        }
        Ok(None)
    })
    .await
}
/// Rename, delete or remove a track from a playlist by its ID. Only SQLite rows change;
/// library tracks and audio files are never touched.
#[tauri::command]
pub async fn library_playlist_edit(
    action: String,
    playlist_id: i64,
    name: Option<String>,
    track_id: Option<i64>,
    from: Option<usize>,
    to: Option<usize>,
    state: State<'_>,
) -> Result<(), String> {
    work(state.inner().clone(), move |s| {
        let _guard = s.operation.lock().map_err(|e| e.to_string())?;
        let conn = s.connection()?;
        edit_playlist(&conn, &action, playlist_id, name, track_id, from, to)
    })
    .await
}
fn edit_playlist(
    conn: &rusqlite::Connection,
    action: &str,
    playlist_id: i64,
    name: Option<String>,
    track_id: Option<i64>,
    from: Option<usize>,
    to: Option<usize>,
) -> Result<(), String> {
    match action {
        "rename" => collections::rename_playlist(conn, playlist_id, &name.ok_or("缺少歌单名称")?),
        "delete" => collections::delete_playlist(conn, playlist_id),
        "remove_track" => {
            collections::remove_from_playlist(conn, playlist_id, track_id.ok_or("缺少歌曲 ID")?)
        }
        "reorder" => {
            let from = from.ok_or("缺少原始位置")?;
            let to = to.ok_or("缺少目标位置")?;
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM playlists WHERE id=?1)",
                    [playlist_id],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            if !exists {
                return Err("歌单不存在".into());
            }
            let count = collections::playlist_track_ids(conn, playlist_id).len();
            if from >= count || to >= count {
                return Err("歌曲位置超出歌单范围".into());
            }
            collections::move_in_playlist(conn, playlist_id, from, to)
        }
        _ => Err("不支持的歌单操作".into()),
    }
}
#[tauri::command]
pub async fn library_playlist_import(
    state: State<'_>,
) -> Result<Option<collections::ImportPlaylistResult>, String> {
    let file = tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .add_filter("歌单文件", &["m3u8", "m3u"])
            .pick_file()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(file) = file else {
        return Ok(None);
    };
    work(state.inner().clone(), move |s| {
        let _guard = s.operation.lock().map_err(|e| e.to_string())?;
        let conn = s.connection()?;
        collections::import_m3u(&conn, &file).map(Some)
    })
    .await
}
#[tauri::command]
pub async fn library_playlist_export(
    playlist_id: i64,
    state: State<'_>,
) -> Result<Option<usize>, String> {
    let name = work(state.inner().clone(), move |s| {
        let conn = s.connection()?;
        collections::playlist_name(&conn, playlist_id)
    })
    .await?;
    let safe_name: String = name
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let default_name = format!(
        "{}.m3u8",
        if safe_name.trim().is_empty() {
            "playlist"
        } else {
            safe_name.trim()
        }
    );
    let dest = tauri::async_runtime::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_file_name(default_name)
            .add_filter("M3U8 歌单", &["m3u8", "m3u"])
            .save_file()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(dest) = dest else {
        return Ok(None);
    };
    work(state.inner().clone(), move |s| {
        let _guard = s.operation.lock().map_err(|e| e.to_string())?;
        let conn = s.connection()?;
        collections::export_m3u8(&conn, playlist_id, &dest).map(Some)
    })
    .await
}
#[tauri::command]
pub async fn library_home(state: State<'_>) -> Result<Home, String> {
    work(state.inner().clone(), |s| s.home()).await
}

#[cfg(test)]
mod management_tests {
    use super::*;
    use std::path::PathBuf;

    struct Fixture {
        root: PathBuf,
        catalog: Catalog,
    }
    impl Fixture {
        fn new() -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root =
                std::env::temp_dir().join(format!("mm-management-{}-{unique}", std::process::id()));
            std::fs::create_dir_all(&root).unwrap();
            let catalog = Catalog::new(root.join("fixture.sqlite"));
            Self { root, catalog }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            assert!(self.root.starts_with(std::env::temp_dir()));
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    fn track(conn: &rusqlite::Connection, path: &str) -> i64 {
        conn.execute("INSERT INTO tracks(path,title,artist,album,album_artist,genre,duration_ms) VALUES(?1,'Fixture','A','B','','',1000)", [path]).unwrap();
        conn.last_insert_rowid()
    }
    fn reorder(
        conn: &rusqlite::Connection,
        id: i64,
        from: Option<usize>,
        to: Option<usize>,
    ) -> Result<(), String> {
        edit_playlist(conn, "reorder", id, None, None, from, to)
    }
    #[test]
    fn remove_folder_command_operation_changes_rows_but_never_files() {
        let fixture = Fixture::new();
        let folder = fixture.root.join("music_100%");
        let neighbor = fixture.root.join("music_100%2");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&neighbor).unwrap();
        let file = folder.join("fixture.flac");
        let keep = neighbor.join("fixture.flac");
        std::fs::write(&file, b"fixture bytes").unwrap();
        std::fs::write(&keep, b"neighbor bytes").unwrap();
        let conn = fixture.catalog.connection().unwrap();
        let folder = folder.to_str().unwrap();
        db::add_folder(&conn, folder).unwrap();
        db::add_folder(&conn, neighbor.to_str().unwrap()).unwrap();
        let removed = track(&conn, file.to_str().unwrap());
        let kept = track(&conn, keep.to_str().unwrap());
        let playlist = collections::create_playlist(&conn, "Fixture").unwrap();
        collections::add_to_playlist(&conn, playlist, removed).unwrap();
        collections::add_to_playlist(&conn, playlist, kept).unwrap();
        remove_folder(&fixture.catalog, folder).unwrap();
        assert_eq!(
            db::load_tracks(&conn)
                .unwrap()
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![kept]
        );
        assert_eq!(collections::playlist_track_ids(&conn, playlist), vec![kept]);
        assert_eq!(
            db::load_folders(&conn).unwrap(),
            vec![neighbor.to_str().unwrap()]
        );
        assert_eq!(std::fs::read(file).unwrap(), b"fixture bytes");
        assert_eq!(std::fs::read(keep).unwrap(), b"neighbor bytes");
        assert!(remove_folder(&fixture.catalog, folder).is_err());
        assert!(remove_folder(&fixture.catalog, "").is_err());
        assert!(remove_folder(&fixture.catalog, fixture.root.to_str().unwrap()).is_err());
        assert_eq!(db::load_tracks(&conn).unwrap().len(), 1);
    }
    #[test]
    fn reorder_branch_validates_empty_missing_and_out_of_range_positions() {
        let conn = db::open_in_memory();
        let id = collections::create_playlist(&conn, "Fixture").unwrap();
        assert!(reorder(&conn, id, Some(0), Some(0)).is_err());
        let ids: Vec<_> = (0..3)
            .map(|i| track(&conn, &format!(r"C:\Fixture\{i}.flac")))
            .collect();
        for &track in &ids {
            collections::add_to_playlist(&conn, id, track).unwrap();
        }
        for (from, to) in [
            (None, Some(0)),
            (Some(0), None),
            (Some(3), Some(0)),
            (Some(0), Some(3)),
            (Some(usize::MAX), Some(0)),
        ] {
            assert!(reorder(&conn, id, from, to).is_err());
            assert_eq!(collections::playlist_track_ids(&conn, id), ids);
        }
        assert!(reorder(&conn, -1, Some(0), Some(1)).is_err());
        reorder(&conn, id, Some(0), Some(2)).unwrap();
        assert_eq!(
            collections::playlist_track_ids(&conn, id),
            vec![ids[1], ids[2], ids[0]]
        );
        reorder(&conn, id, Some(2), Some(0)).unwrap();
        reorder(&conn, id, Some(1), Some(1)).unwrap();
        assert_eq!(collections::playlist_track_ids(&conn, id), ids);
        assert_eq!(db::load_tracks(&conn).unwrap().len(), 3);
    }
}
