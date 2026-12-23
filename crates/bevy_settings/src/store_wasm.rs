use crate::Damaged;
use web_sys::{window, Storage};

/// Persistent storage which uses browser local storage.
#[derive(Clone)]
pub(crate) struct SettingsStore {
    app_name: String,
}

impl SettingsStore {
    /// Construct a new settings store for browser local storage.
    ///
    /// # Arguments
    /// * `app_name` - The name of the application. See [`crate::SettingsPlugin`] for usage.
    pub fn new(app_name: &str) -> Self {
        Self {
            app_name: app_name.to_owned(),
        }
    }

    /// Returns the storage key for a given filename. This consists of the app name combined
    /// with the filename.
    fn storage_key(&self, filename: &str) -> String {
        format!("{}-{}", self.app_name, filename)
    }

    /// Where the settings file called `filename` is, for messages about it.
    pub(crate) fn location(&self, filename: &str) -> String {
        format!("local storage `{}`", self.storage_key(filename))
    }

    /// Save a [`toml::Table`] to browser storage. The item is either replaced whole or, when
    /// this returns why it could not be, left as it was.
    ///
    /// # Arguments
    /// * `filename` - the name of the file to be saved
    /// * `contents` - the contents of the file
    pub(crate) fn save(&self, filename: &str, contents: &toml::Table) -> Result<(), String> {
        let Some(storage) = storage() else {
            return Ok(());
        };
        storage
            .set_item(&self.storage_key(filename), &contents.to_string())
            .map_err(|e| format!("{e:?}"))
    }

    /// Deserialize a [`toml::Table`]. If the file does not exist, `None` will
    /// be returned. One which cannot be read is copied aside, so that no save replaces it.
    ///
    /// # Arguments
    /// * `filename` - The name of the settings file, without the file extension.
    /// * `copy_damaged` - Whether one that cannot be read may be copied.
    pub(crate) fn load(
        &self,
        filename: &str,
        copy_damaged: bool,
    ) -> Result<Option<toml::Table>, Damaged> {
        let key = self.storage_key(filename);
        let Some((storage, text)) =
            storage().and_then(|s| s.get_item(&key).ok().flatten().map(|text| (s, text)))
        else {
            return Ok(None);
        };
        toml::from_str(&text).map(Some).map_err(|e| {
            let free = (1..)
                .map(|n| match n {
                    1 => format!("{key}.bad"),
                    n => format!("{key}.bad{n}"),
                })
                .find(|kept| !matches!(storage.get_item(kept), Ok(Some(_))))
                .expect("the names do not run out");
            Damaged {
                why: e.to_string(),
                kept: (copy_damaged && storage.set_item(&free, &text).is_ok())
                    .then(|| format!("local storage `{free}`")),
            }
        })
    }
}

fn storage() -> Option<Storage> {
    window()?.local_storage().ok()?
}
