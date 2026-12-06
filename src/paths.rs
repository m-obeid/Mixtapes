//! On-disk locations. Identical to the Python app so an upgrade keeps the
//! saved session, preferences and stream cache.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// The pref holding a download folder the listener chose. Applied at the next start.
pub const MUSIC_FOLDER_PREF: &str = "download_folder";

#[derive(Clone, Debug)]
pub struct Paths {
    /// $XDG_DATA_HOME/muse
    pub data_dir: PathBuf,
    /// $XDG_CACHE_HOME/muse
    pub cache_dir: PathBuf,
    /// $XDG_CACHE_HOME/muse/streams, one JSON file per video id.
    pub stream_cache_dir: PathBuf,
    /// Browser headers captured at login.
    pub auth_file: PathBuf,
    /// User preferences (renderer, download format, appearance).
    pub prefs_file: PathBuf,
    /// Developer config (debug_logs).
    pub config_file: PathBuf,
    /// Where downloads live, when something other than ~/Music/Mixtapes.
    /// The listener's choice, read at startup. Tests set it, and MIXTAPES_MUSIC_DIR sets it for a demo run.
    music_override: Option<PathBuf>,
}

impl Paths {
    pub fn discover() -> Self {
        let data_dir = glib::user_data_dir().join("muse");
        let cache_dir = glib::user_cache_dir().join("muse");
        let stream_cache_dir = cache_dir.join("streams");
        for dir in [&data_dir, &stream_cache_dir] {
            if let Err(err) = std::fs::create_dir_all(dir) {
                tracing::warn!(?dir, %err, "could not create directory");
            }
        }
        let prefs_file = data_dir.join("prefs.json");
        let chosen = read_object(&prefs_file).get(MUSIC_FOLDER_PREF).and_then(Value::as_str).filter(|p| !p.is_empty()).map(PathBuf::from);
        Self {
            auth_file: data_dir.join("headers_auth.json"),
            prefs_file,
            config_file: data_dir.join("config.json"),
            data_dir,
            cache_dir,
            stream_cache_dir,
            music_override: std::env::var_os("MIXTAPES_MUSIC_DIR").map(PathBuf::from).or(chosen),
        }
    }

    /// Paths rooted in a temporary directory, so a test never touches the
    /// real music folder or preferences.
    #[cfg(test)]
    pub fn for_tests(root: &Path) -> Self {
        let data_dir = root.join("data");
        let cache_dir = root.join("cache");
        std::fs::create_dir_all(&data_dir).expect("test data dir");
        Self {
            auth_file: data_dir.join("headers_auth.json"),
            prefs_file: data_dir.join("prefs.json"),
            config_file: data_dir.join("config.json"),
            stream_cache_dir: cache_dir.join("streams"),
            data_dir,
            cache_dir,
            music_override: Some(root.join("Music/Mixtapes")),
        }
    }

    /// ~/Music/Mixtapes, where downloads and mirrored playlist covers live.
    pub fn music_dir(&self) -> PathBuf {
        if let Some(dir) = &self.music_override {
            return dir.clone();
        }
        // HOME is /data, which apps cannot write. GLib's data dir sits in the
        // app's own folder on shared storage, so Music goes beside it.
        #[cfg(target_os = "android")]
        if let Some(files) = glib::user_data_dir().parent() {
            return files.join("Music/Mixtapes");
        }
        glib::user_special_dir(glib::UserDirectory::Music).unwrap_or_else(|| glib::home_dir().join("Music")).join("Mixtapes")
    }

    /// <music_dir>/Playlists/<title>.jpg, a playlist's mirrored cover. None for an empty title.
    pub fn playlist_cover_path(&self, title: &str) -> Option<PathBuf> {
        if title.is_empty() {
            return None;
        }
        Some(self.music_dir().join("Playlists").join(format!("{}.jpg", sanitize_filename(title))))
    }

    /// The mirrored cover when a copy exists on disk.
    pub fn local_playlist_cover(&self, title: &str) -> Option<PathBuf> {
        self.playlist_cover_path(title).filter(|p| p.is_file())
    }

    pub fn read_prefs(&self) -> Map<String, Value> {
        read_object(&self.prefs_file)
    }

    pub fn read_config(&self) -> Map<String, Value> {
        read_object(&self.config_file)
    }

    /// Merge changes into prefs.json, creating the file if needed.
    pub fn update_prefs(&self, apply: impl FnOnce(&mut Map<String, Value>)) {
        let mut prefs = self.read_prefs();
        apply(&mut prefs);
        let write = serde_json::to_vec(&Value::Object(prefs)).map_err(std::io::Error::other).and_then(|bytes| std::fs::write(&self.prefs_file, bytes));
        if let Err(err) = write {
            tracing::warn!(%err, "could not save prefs.json");
        }
    }
}

fn read_object(path: &Path) -> Map<String, Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Map::new();
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// Port of downloads._sanitize_filename: strip characters filesystems reject and cap the length.
pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name.chars().filter(|c| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')).collect();
    let mut trimmed = cleaned.trim_matches(|c| c == '.' || c == ' ').to_owned();
    while trimmed.len() > 200 {
        trimmed.pop();
    }
    let trimmed = trimmed.trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() { "Unknown".to_owned() } else { trimmed.to_owned() }
}
