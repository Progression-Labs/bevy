use crate::Damaged;
use bevy_log::{debug, warn};
use bevy_platform::dirs::preferences_dir;
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

/// Persistent storage which uses the local filesystem. Settings will be located in the
/// OS-specific directory for user settings.
#[derive(Clone)]
pub(crate) struct SettingsStore {
    base_path: Option<PathBuf>,
}

impl SettingsStore {
    /// Construct a new filesystem settings store.
    ///
    /// # Arguments
    /// * `app_name` - The name of the application. See [`crate::SettingsPlugin`] for usage.
    pub(crate) fn new(app_name: &str) -> Self {
        Self {
            base_path: if let Some(base_dir) = preferences_dir() {
                let prefs_path = base_dir.join(app_name);
                debug!("Settings path: {:?}", prefs_path);
                Some(prefs_path)
            } else {
                warn!("Could not find user configuration directories");
                None
            },
        }
    }

    /// A store which keeps its files in `dir`.
    #[cfg(test)]
    pub(crate) fn in_dir(dir: PathBuf) -> Self {
        Self {
            base_path: Some(dir),
        }
    }

    /// Save a [`toml::Table`] to disk. The file is either replaced whole or, when this returns
    /// why it could not be, left as it was.
    ///
    /// # Arguments
    /// * `filename` - the name of the file to be saved
    /// * `contents` - the contents of the file
    pub(crate) fn save(&self, filename: &str, contents: &toml::Table) -> Result<(), String> {
        let Some(base_path) = &self.base_path else {
            return Ok(());
        };
        fs::create_dir_all(base_path).map_err(|e| format!("{}: {e}", base_path.display()))?;

        // Written beside it, under a name of this process's own: two copies of an app would
        // otherwise write into one another's.
        let temp_path = base_path.join(format!("{filename}.toml.{}.new", std::process::id()));
        write_through(&temp_path, contents.to_string().as_bytes())
            .and_then(|()| fs::rename(&temp_path, base_path.join(format!("{filename}.toml"))))
            .map_err(|e| {
                let _ = fs::remove_file(&temp_path);
                e.to_string()
            })
    }

    /// Where the settings file called `filename` is, for messages about it.
    pub(crate) fn location(&self, filename: &str) -> String {
        match &self.base_path {
            Some(base_path) => base_path
                .join(format!("{filename}.toml"))
                .display()
                .to_string(),
            None => format!("{filename}.toml"),
        }
    }

    /// Deserialize a [`toml::Table`] from disk. If the file does not exist, `None` will
    /// be returned. One which cannot be read is moved aside, so that no save replaces it.
    ///
    /// # Arguments
    /// * `filename` - The name of the settings file, without the file extension.
    /// * `move_damaged` - Whether one that cannot be read may be moved.
    pub(crate) fn load(
        &self,
        filename: &str,
        move_damaged: bool,
    ) -> Result<Option<toml::Table>, Damaged> {
        let Some(base_path) = &self.base_path else {
            return Ok(None);
        };

        let file_path = base_path.join(format!("{filename}.toml"));
        decode_toml_file(&file_path).map_err(|why| {
            let kept = move_damaged
                .then(|| set_aside(&file_path))
                .and_then(|moved| {
                    moved
                        .inspect_err(|e| warn!("Could not move {} aside: {e}", file_path.display()))
                        .ok()
                })
                .map(|kept| kept.display().to_string());
            Damaged { why, kept }
        })
    }
}

/// Write `bytes` to `file` and wait until the disk has them: renamed before that, a power cut
/// can leave the new name on an empty file.
fn write_through(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = fs::File::create(file)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Rename `file` to the first free one of `<name>.bad`, `<name>.bad2`, ...
fn set_aside(file: &Path) -> std::io::Result<PathBuf> {
    let free = (1..)
        .map(|n| match n {
            1 => file.with_added_extension("bad"),
            n => file.with_added_extension(format!("bad{n}")),
        })
        .find(|kept| fs::symlink_metadata(kept).is_err())
        .expect("the names do not run out");
    fs::rename(file, &free)?;
    Ok(free)
}

/// Load a settings file from disk in TOML format: `None` if there is none.
fn decode_toml_file(file: &Path) -> Result<Option<toml::Table>, String> {
    match fs::read_to_string(file) {
        Ok(text) => toml::from_str(&text).map(Some).map_err(|e| e.to_string()),
        // Settings file does not exist yet.
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) mod tests {
    use super::*;

    /// A directory of the test's own, gone with it.
    pub(crate) struct Dir(pub(crate) PathBuf);

    impl Dir {
        pub(crate) fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("bevy-settings-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// Where this process writes a file before it takes its name.
        pub(crate) fn unfinished(&self, filename: &str) -> PathBuf {
            self.0
                .join(format!("{filename}.toml.{}.new", std::process::id()))
        }

        pub(crate) fn store(&self) -> SettingsStore {
            SettingsStore::in_dir(self.0.clone())
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn table(volume: i64) -> toml::Table {
        toml::Table::from_iter([("volume".to_string(), toml::Value::Integer(volume))])
    }

    /// What `file` holds, if it is a file. A save that goes wrong here can leave a link to
    /// `/dev/full` under its name, and that one reads as zeros without end.
    fn text(file: &Path) -> Option<String> {
        let is_file = fs::symlink_metadata(file).is_ok_and(|m| m.is_file());
        is_file.then(|| fs::read_to_string(file).ok())?
    }

    /// The disk is full: what was saved before is still there, whole.
    #[test]
    fn a_save_the_disk_has_no_room_for_leaves_the_last_one() {
        let dir = Dir::new("full");
        let file = dir.0.join("audio.toml");
        fs::write(&file, "volume = 7\n").unwrap();
        std::os::unix::fs::symlink("/dev/full", dir.unfinished("audio")).unwrap();
        assert!(dir.store().save("audio", &table(3)).is_err());
        assert_eq!(text(&file).as_deref(), Some("volume = 7\n"));
        // Nor is the one that was cut short left lying about.
        assert!(fs::symlink_metadata(dir.unfinished("audio")).is_err());
    }

    /// A file that does not parse is somewhere still after the next save, and so is a second one.
    #[test]
    fn a_damaged_file_is_kept() {
        let dir = Dir::new("damaged");
        let store = dir.store();
        for (broken, name) in [
            ("volume = = 7\n", "audio.toml.bad"),
            ("volume = 7\n[", "audio.toml.bad2"),
        ] {
            fs::write(dir.0.join("audio.toml"), broken).unwrap();
            let kept = dir.0.join(name);
            assert_eq!(
                store.load("audio", true).unwrap_err().kept,
                Some(kept.display().to_string())
            );
            store.save("audio", &table(3)).unwrap();
            assert_eq!(text(&kept).as_deref(), Some(broken));
        }
        assert_eq!(store.load("audio", true), Ok(Some(table(3))));
    }
}
