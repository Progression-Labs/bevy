//! Framework for saving and loading user settings files in Bevy
//! applications.
//!
//! The core of the framework is [`SettingsPlugin`], which
//! loads and synchronizes settings with the filesystem or browser
//! local storage, depending on platform.
//!
//! Settings are loaded into resources that implement [`SettingsGroup`](trait@SettingsGroup),
//! which is best implemented using the derive macro [`SettingsGroup`](derive@SettingsGroup).
//! In addition, the resource must have the `#[reflect(SettingsGroup, Default)]` annotation in
//! order to be saved and loaded by the plugin.
//!
//! Once all these conditions are met, and when [`SettingsPlugin`] is added, systems can query
//! for settings using [`Res`] and [`ResMut`] like any other resource.
//!
//! Refer to [`SettingsPlugin`] for detailed usage information.

use core::any::TypeId;
use core::time::Duration;
use serde::ser::SerializeMap;
use std::collections::HashMap;

use bevy_app::{App, Plugin, PostUpdate};
use bevy_ecs::{
    change_detection::{Mut, Tick},
    message::{Message, MessageWriter},
    reflect::{AppTypeRegistry, ReflectComponent, ReflectResource},
    resource::Resource,
    schedule::IntoScheduleConfigs,
    system::{Command, Commands, Res, ResMut},
    world::World,
};
pub use bevy_ecs_macros::SettingsGroup;
use bevy_log::{debug, error, warn};
use bevy_reflect::{
    enums::DynamicEnum,
    prelude::ReflectDefault,
    serde::{ReflectSerializerProcessor, TypedReflectDeserializer, TypedReflectSerializer},
    CreateTypeData, FromReflect, PartialReflect, Reflect, ReflectMut, TypeInfo, TypePath,
    TypeRegistration, TypeRegistry,
};

#[cfg(not(target_family = "wasm"))]
mod store_fs;

#[cfg(target_family = "wasm")]
mod store_wasm;

use bevy_tasks::{block_on, IoTaskPool, Task};
use bevy_time::{Real, Time, Timer, TimerMode};
use serde::de::DeserializeSeed;
#[cfg(not(target_family = "wasm"))]
use store_fs::SettingsStore;

#[cfg(target_family = "wasm")]
use store_wasm::SettingsStore;

/// Plugin to orchestrate loading and saving settings.
///
/// When added to an app, `SettingsPlugin` will load settings from storage (either the filesystem
/// or browser local storage) into resources that implement the [`SettingsGroup`](trait@SettingsGroup),
/// [`Default`], and [`Reflect`] traits, and, in
/// addition, are also annotated with `#[reflect(Default, SettingsGroup)]`. The plugin can also be used
/// to write these settings back to storage after they are changed by sending the [`SaveSettingsDeferred`]
/// or [`SaveSettingsSync`] commands.
///
/// You are required to provide a unique application name, so that your settings don't overwrite
/// those of other apps. To ensure global uniqueness, it is recommended to use a
/// [reverse domain name](https://en.wikipedia.org/wiki/Reverse_domain_name_notation),
/// e.g. "com.example.myapp". The plugin will create a directory with that name in the
/// appropriate filesystem location (depending on platform) for app settings. For platforms
/// without filesystems, other storage mechanisms will be used.
///
/// If you do not have a domain name and cannot
/// afford one, use a reverse domain based on the URL of your repo (GitHub, GitLab, Codeberg
/// and so on).
///
/// # Storage location and format
///
/// Settings are stored as **TOML** files. Each [`SettingsGroup`] type becomes a top-level section
/// in the file. The default filename is `settings`, which produces `settings.toml`.
///
/// On desktop platforms, files are written to `{preferences_dir()}/{app_name}/{filename}.toml`,
/// where [`preferences_dir()`](bevy_platform::dirs::preferences_dir) is provided by
/// [`bevy_platform::dirs::preferences_dir`]. With `app_name = "com.example.myapp"` and the default
/// filename, typical paths are:
///
/// - Linux: `~/.config/com.example.myapp/settings.toml` (or under `$XDG_CONFIG_HOME` when set)
/// - macOS: `~/Library/Preferences/com.example.myapp/settings.toml`
/// - Windows: `%LocalAppData%\com.example.myapp\settings.toml`
///
/// On Wasm, settings are stored in browser `localStorage` under the key
/// `{app_name}-{filename}` as a TOML string.
///
/// A file with one [`SettingsGroup`] named `counter` might look like:
///
/// ```toml
/// [counter]
/// count = 5
/// enabled = true
/// ```
///
/// Use `settings_group(file = "...")` on a [`SettingsGroup`] to write to a different file in the
/// same app directory (see [`SettingsGroup`] for details).
///
/// Adding this plugin causes an immediate load of settings (from either the filesystem or
/// browser local storage, depending on platform).
///
/// When using this plugin, care must be taken to ensure that plugins execute in the proper order.
/// Loading settings causes registered settings to be inserted into the world as bevy resources.
/// You cannot access these values before they are loaded, but you may want to use the loaded values
/// when configuring other plugins. For this reason, it's generally a good idea to initialize and
/// load settings before other plugins. The settings plugin does not depend on any other
/// plugins.
///
/// In many cases, you may want to introduce additional "glue" plugins that copy setting
/// properties after they are loaded. For example, the
/// [`WindowPlugin`](https://docs.rs/bevy/latest/bevy/prelude/struct.WindowPlugin.html) plugin knows
/// nothing about settings, but if you want the window size and position to persist between runs
/// you can add an additional plugin which copies the window settings from the resource to the
/// actual window entity.
///
/// Saving of settings is not automatic; the recommended practice is to issue a
/// [`SaveSettingsDeferred`] command after modifying a settings resource. This will wait for
/// a short interval and then spawn an i/o task to write out the changed settings file. You can
/// also issue a [`SaveSettingsSync::IfChanged`] command immediately before exiting the app.
/// Note that on some platforms, depending on how the user exits (such as invoking Command-Q on
/// ``MacOS``) there may be no opportunity to intercept the app exit event, so the most reliable
/// approach is to use both techniques: deferred save and save-on-exit.
///
/// Saving is crash-resistant: if the app crashes in the middle of a save, the power goes or the
/// disk is full, the settings file will not be corrupted (it writes to a temporary file first,
/// waits until the disk has it, then uses atomic operations to replace the previous file). A save
/// that failed is tried again. A file that cannot be read is kept under another name before
/// anything is saved in its place. Both are told to the app as [`SettingsTrouble`].
pub struct SettingsPlugin {
    /// The unique name of the application.
    pub app_name: String,
    /// The files are only read: nothing is saved, and one that cannot be read stays where it is.
    /// For a run whose settings are not the user's to find again (a test, a second copy of the
    /// app beside the first).
    pub read_only: bool,
}

impl SettingsPlugin {
    /// Construct a new `SettingsPlugin` for the given application name.
    pub fn new(app_name: &str) -> Self {
        Self {
            app_name: app_name.to_string(),
            read_only: false,
        }
    }

    /// With [`read_only`](Self::read_only) set as `read_only`.
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }
}

impl Plugin for SettingsPlugin {
    fn build(&self, app: &mut App) {
        let app_name = self.app_name.clone();
        let world = app.world();
        let last_save = world.read_change_tick();

        // Get the type registry and clone the Arc so we don't have to worry about borrowing.
        let Some(app_types) = world.get_resource::<AppTypeRegistry>() else {
            return;
        };
        let app_types = app_types.clone();
        let types = app_types.read();

        app.add_message::<SettingsTrouble>();
        let world = app.world_mut();
        let mut file_index = build_settings_registry(&app_name, &types, last_save);
        file_index.read_only = self.read_only;

        // Now load each of the toml files we discovered, and apply their properties to
        // the resources in the world.
        for (filename, manifest) in file_index.files.iter_mut() {
            load_settings_file(
                world,
                &file_index.store,
                filename,
                manifest,
                &types,
                self.read_only,
            );
        }

        // Cache the index so that we don't have to do it again when saving (and also makes
        // saving more deterministic).
        drop(types);
        world.insert_resource::<SettingsFileRegistry>(file_index);

        app.add_systems(PostUpdate, (finish_saves, handle_delayed_save).chain());
    }
}

/// Something went wrong with a settings file, and the user may want to know. Each is also logged.
#[derive(Message, Clone, Debug, PartialEq, Eq)]
pub enum SettingsTrouble {
    /// The file could not be read, so its settings are at their defaults. Written as the app is
    /// built, so a reader that runs from the first frame on sees it.
    Damaged {
        /// Where the file is.
        file: String,
        /// Why it could not be read.
        why: String,
        /// Where it is kept now. `None` if it could not be moved: it stays where it was, and
        /// nothing is saved over it.
        kept: Option<String>,
    },
    /// The file could not be saved; what was saved last is still there. It is tried again until it
    /// can be, and this is written once until then.
    NotSaved {
        /// Where the file is.
        file: String,
        /// Why it could not be saved.
        why: String,
    },
}

/// A settings file that could not be read.
#[derive(Debug, PartialEq)]
struct Damaged {
    /// Why not.
    why: String,
    /// Where it was moved to, if it could be.
    kept: Option<String>,
}

/// Trait which identifies a type as corresponding to a section with a settings file.
///
/// In order for [`SettingsPlugin`] to do anything with types that implement this trait, the type must also
/// be annotated with `#[reflect(SettingsGroup, Default)]`.
///
/// You can override the name of the section with `settings_group(group = "<name>")`.
/// For enum `SettingGroup`s, you can also override the name of its key with `settings_group(key = "<name>")`
/// The name should be in ``snake_case`` to be consistent with TOML style.
/// If there is a collision between names (multiple resources have the same name) then
/// the resulting properties will be merged into a single section.
///
/// You can also control which file the type gets saved to via
/// `settings_group(file = "<filename>")`. This should be the base name of the file without the
/// extension. The default name is `settings`, which will cause the settings to be written out
/// to `settings.toml` in the app's settings directory.
///
/// Since these resources are loaded from storage, it is possible for them to be modified by hand by users,
/// so it's important to not rely on the validity of the data. In particular, it is important to ensure you do not
/// rely on any invariants of the input data to ensure safety elsewhere in your code.
pub trait SettingsGroup: Resource + Reflect + Default {
    /// The name of the logical section within the settings file.
    fn settings_group_name() -> &'static str;

    /// The key name within the settings file.
    /// For structs, this should be set to `None`; The struct’s field names will be used as keys.
    /// For enums, the `SettingsGroup` will use this key name within the settings file for its sole key-value pair.
    /// This is typically the same as the group name, but can be customized.
    fn settings_key_name() -> Option<&'static str>;

    /// The name of the configuration file that contains this settings group.
    // TODO: Eventually convert this into an enum which represents various configuration sources.
    fn settings_source() -> Option<&'static str>;
}

/// Reflected data from a [`SettingsGroup`].
#[derive(Clone)]
pub struct ReflectSettingsGroup {
    /// The name of the logical section within the settings file.
    settings_group_name: &'static str,
    /// The key name within the settings file. Should only be `Some` for enums.
    settings_key_name: Option<&'static str>,
    /// The name of the settings file, defaults to "settings".
    settings_source: Option<&'static str>,
}

impl ReflectSettingsGroup {
    /// Returns the groups's name.
    pub fn settings_group_name(&self) -> &'static str {
        self.settings_group_name
    }

    /// Returns the key name within the settings file of this group. Should only be `Some` for enums.
    pub fn settings_key_name(&self) -> Option<&'static str> {
        self.settings_key_name
    }

    /// Returns the name of this group's settings file.
    pub fn settings_source(&self) -> Option<&'static str> {
        self.settings_source
    }
}

impl<T: SettingsGroup + FromReflect + TypePath> CreateTypeData<T> for ReflectSettingsGroup {
    fn create_type_data(_input: ()) -> Self {
        ReflectSettingsGroup {
            settings_group_name: T::settings_group_name(),
            settings_key_name: T::settings_key_name(),
            settings_source: T::settings_source(),
        }
    }

    fn insert_dependencies(type_registration: &mut TypeRegistration) {
        type_registration.register_type_data::<ReflectResource, T>();
    }
}

/// List of resource types that will be associated with a specific settings file.
/// Also tracks when that file was last written or read.
#[derive(Default)]
struct SettingsFileManifest {
    last_save: Tick,
    resource_types: Vec<TypeId>,
    /// The save under way in another thread. No other of this file starts before it is done.
    writing: Writing,
    /// The last save failed: what it held is still to be saved.
    unsaved: bool,
    /// The file could be neither read nor moved aside: nothing is saved over it.
    held: bool,
}

/// A save under way, seen through to its end if the app ends first.
#[derive(Default)]
struct Writing(Option<Task<Result<(), String>>>);

impl Drop for Writing {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            let _ = block_on(task);
        }
    }
}

impl SettingsFileManifest {
    /// A save of this file, at `file`, came to its end: what there is to tell.
    fn saved(&mut self, file: String, done: Result<(), String>) -> Option<SettingsTrouble> {
        let failed_before = core::mem::replace(&mut self.unsaved, done.is_err());
        let why = done.err()?;
        if failed_before {
            return None;
        }
        error!("{file} could not be saved ({why}); it is as it was, and will be tried again");
        Some(SettingsTrouble::NotSaved { file, why })
    }
}

/// How long until a save that failed is tried again.
const TRY_AGAIN: Duration = Duration::from_secs(10);

/// How long until a save that found the last one still being written is tried again.
const STILL_WRITING: Duration = Duration::from_millis(100);

/// Records the game tick when settings were last loaded or saved. This is used to determine
/// which settings files have changed and need to be saved. Also tracks which settings files
/// are associated with which resource types.
#[derive(Resource)]
struct SettingsFileRegistry {
    /// Where the files are.
    store: SettingsStore,

    /// List of known settings files, determined by scanning reflection registry.
    files: HashMap<&'static str, SettingsFileManifest>,

    /// Timer used for batched saving.
    save_timer: Timer,

    /// Nothing is saved ([`SettingsPlugin::read_only`]).
    read_only: bool,
}

impl SettingsFileRegistry {
    /// Save what has changed after `delay`, counted from now.
    fn save_in(&mut self, delay: Duration) {
        self.save_timer.set_duration(delay);
        self.save_timer.reset();
        self.save_timer.unpause();
    }
}

/// A Command which saves settings to disk. This blocks the command queue until saving
/// is complete.
#[derive(Default, PartialEq)]
pub enum SaveSettingsSync {
    /// Save settings only if they have changed since the most recent load or save.
    #[default]
    IfChanged,
    /// Save settings unconditionally.
    Always,
}

impl Command for SaveSettingsSync {
    type Out = ();

    fn apply(self, world: &mut World) {
        save_settings(world, false, self == SaveSettingsSync::Always);
    }
}

/// A [`Command`] which saves settings to disk. Actual file system operations happen in another thread.
#[derive(Default, PartialEq)]
pub enum SaveSettings {
    /// Save settings only if they have changed since the most recent load or save.
    #[default]
    IfChanged,
    /// Save settings unconditionally.
    Always,
}

impl Command for SaveSettings {
    type Out = ();

    fn apply(self, world: &mut World) {
        save_settings(world, true, self == SaveSettings::Always);
    }
}

/// A Command which saves changed settings after a delay. This is debounced: issuing this
/// command multiple times resets the delay timer each time. This is meant to be used for settings
/// which change at a high frequency, such as dragging a slider which controls the game's audio
/// volume. The default delay is 1.0 seconds.
pub struct SaveSettingsDeferred(pub Duration);

impl Default for SaveSettingsDeferred {
    fn default() -> Self {
        Self(Duration::from_secs(1))
    }
}

impl Command for SaveSettingsDeferred {
    type Out = ();

    fn apply(self, world: &mut World) {
        let Some(mut registry) = world.get_resource_mut::<SettingsFileRegistry>() else {
            return;
        };

        registry.save_in(self.0);
    }
}

fn save_settings(world: &mut World, use_async: bool, force: bool) {
    // Browser storage has no other thread to be written from.
    let use_async = use_async && cfg!(not(target_arch = "wasm32"));
    // What changes from here on is newer than this save, within the same system too.
    let this_run = world.increment_change_tick();
    let Some(app_types) = world.get_resource::<AppTypeRegistry>() else {
        return;
    };
    let app_types = app_types.clone();
    let types = app_types.read();

    let found = world.try_resource_scope(|world, mut registry: Mut<SettingsFileRegistry>| {
        let registry = &mut *registry;
        if registry.read_only {
            return;
        }
        let mut trouble = Vec::new();
        let mut still_writing = false;
        for (filename, manifest) in registry.files.iter_mut() {
            if let Some(task) = &manifest.writing.0 {
                if use_async && !task.is_finished() {
                    still_writing = true;
                    continue;
                }
                let done = block_on(manifest.writing.0.take().unwrap());
                trouble.extend(manifest.saved(registry.store.location(filename), done));
            }
            let wanted = force || manifest.unsaved || has_settings_changed(world, manifest);
            if manifest.held || !wanted {
                continue;
            }
            let table = resources_to_toml(world, &types, manifest);
            manifest.last_save = this_run;
            if use_async {
                let (store, filename) = (registry.store.clone(), *filename);
                manifest.writing.0 =
                    Some(IoTaskPool::get().spawn(async move { store.save(filename, &table) }));
            } else {
                let done = registry.store.save(filename, &table);
                trouble.extend(manifest.saved(registry.store.location(filename), done));
            }
        }
        if still_writing {
            registry.save_in(STILL_WRITING);
        }
        world.write_message_batch(trouble);
    });
    if found.is_none() {
        warn!("Settings registry not found - did you forget to install the SettingsPlugin?");
    }
}

/// Hears from the saves that were made in another thread, and has those that failed tried again.
fn finish_saves(
    mut settings: ResMut<SettingsFileRegistry>,
    mut trouble: MessageWriter<SettingsTrouble>,
) {
    let settings = &mut *settings;
    for (filename, manifest) in settings.files.iter_mut() {
        if let Some(task) = manifest.writing.0.take_if(|task| task.is_finished()) {
            let file = settings.store.location(filename);
            trouble.write_batch(manifest.saved(file, block_on(task)));
        }
    }
    let waiting = !settings.save_timer.is_paused() && !settings.save_timer.is_finished();
    if !waiting && settings.files.values().any(|manifest| manifest.unsaved) {
        settings.save_in(TRY_AGAIN);
    }
}

fn has_settings_changed(world: &World, manifest: &SettingsFileManifest) -> bool {
    let this_run = world.read_change_tick();
    manifest.resource_types.iter().any(|r| {
        let Some(component_id) = world.components().get_id(*r) else {
            return false;
        };
        if let Some(resource_change) = world.get_resource_change_ticks_by_id(component_id) {
            return resource_change.is_changed(manifest.last_save, this_run);
        }
        false
    })
}

struct SettingsSerializerProcessor;

impl ReflectSerializerProcessor for SettingsSerializerProcessor {
    fn try_serialize<S>(
        &self,
        value: &dyn PartialReflect,
        _registry: &TypeRegistry,
        serializer: S,
    ) -> Result<Result<S::Ok, S>, S::Error>
    where
        S: serde::Serializer,
    {
        let Some(type_info) = value.get_represented_type_info() else {
            return Ok(Err(serializer));
        };

        let is_option = type_info.type_path_table().module_path() == Some("core::option")
            && type_info.type_path_table().ident() == Some("Option");

        let is_none = is_option
            && value
                .reflect_ref()
                .as_enum()
                .is_ok_and(|enum_value| enum_value.variant_name() == "None");

        // If the value is None, serialize as an empty map
        if is_none {
            let map = serializer.serialize_map(Some(0))?;
            return Ok(Ok(SerializeMap::end(map)?));
        }

        Ok(Err(serializer))
    }
}

fn resources_to_toml(
    world: &World,
    types: &TypeRegistry,
    manifest: &SettingsFileManifest,
) -> toml::map::Map<String, toml::Value> {
    let mut table = toml::Table::new();

    for tid in manifest.resource_types.iter() {
        let ty = types.get(*tid).unwrap();

        let Some(cmp) = ty.data::<ReflectComponent>() else {
            continue;
        };

        let Some(reflect_settings_group) = ty.data::<ReflectSettingsGroup>() else {
            continue;
        };

        let settings_group = reflect_settings_group.settings_group_name;
        let settings_key = reflect_settings_group.settings_key_name;

        let Some(component_id) = world.components().get_id(*tid) else {
            continue;
        };

        let Some(res_entity) = world.resource_entities().get(component_id) else {
            continue;
        };
        let res_entity_ref = world.entity(res_entity);
        let Some(reflect) = cmp.reflect(res_entity_ref) else {
            continue;
        };

        let serializer = TypedReflectSerializer::with_processor(
            reflect.as_partial_reflect(),
            types,
            &SettingsSerializerProcessor,
        );

        let toml_value = if let Some(settings_key) = settings_key {
            // convert toml value into a key value pair if settings_key is set. settings_key is only set for enums
            toml::Value::Table(toml::Table::from_iter([(
                settings_key.to_string(),
                toml::Value::try_from(serializer).unwrap(),
            )]))
        } else {
            // Otherwise, the whole struct is serialized into toml
            toml::Value::try_from(serializer).unwrap()
        };

        match (
            toml_value.as_table(),
            table
                .get_mut(settings_group)
                .and_then(|value| value.as_table_mut()),
        ) {
            (Some(from), Some(to)) => {
                // Merge the tables
                for (key, value) in from.iter() {
                    to.insert(key.clone(), value.clone());
                }
            }
            _ => {
                table.insert(settings_group.to_string(), toml_value);
            }
        };
    }

    table
}

/// Builds the settings file registry by scanning the type registry for settings resources.
/// This is separated from loading to enable testing without file I/O.
///
/// Returns the [`SettingsFileRegistry`] that tracks which resources are associated with
/// which settings files.
fn build_settings_registry(
    app_name: &str,
    types: &TypeRegistry,
    last_save: Tick,
) -> SettingsFileRegistry {
    // Build an index that remembers all of the resource types that are to be saved to
    // each individual settings file.
    let mut file_index = SettingsFileRegistry {
        store: SettingsStore::new(app_name),
        files: HashMap::new(),
        save_timer: Timer::new(Duration::from_secs(1), TimerMode::Once),
        read_only: false,
    };
    file_index.save_timer.pause(); // Ensure timer is initially paused

    let mut errors = Vec::new();
    // Scan through types looking for resources that have the necessary traits and
    // annotations.
    for ty in types.iter() {
        // All types that are relevant
        let Some(reflect_group) = ty.data::<ReflectSettingsGroup>() else {
            continue;
        };

        if !ty.contains::<ReflectDefault>() {
            // Collect all the errors into a single list so that a user can see all of them at once rather than chasing them
            // down one by one as they fix the errors.
            errors.push(format!(
                "Type {} has #[reflect(SettingsGroup)], which requires #[reflect(Default)] in order to save or load.",
                ty.type_info().type_path()
            ));
            continue;
        };

        // If no filename is specified, use "settings"
        let filename = reflect_group.settings_source.unwrap_or("settings");
        let pending_file = file_index.files.entry(filename).or_default();
        pending_file.last_save = last_save;
        pending_file.resource_types.push(ty.type_id());
    }
    if !errors.is_empty() {
        panic!("{}", errors.join("\n"));
    }

    file_index
}

/// Loads a single settings file and applies its values to the world's resources.
fn load_settings_file(
    world: &mut World,
    store: &SettingsStore,
    filename: &str,
    manifest: &mut SettingsFileManifest,
    types: &TypeRegistry,
    read_only: bool,
) {
    // Load the TOML file
    let file = store.location(filename);
    let toml = match store.load(filename, !read_only) {
        Ok(Some(toml)) => Some(toml),
        Ok(None) => {
            // A fresh install has none yet: every setting starts at its default.
            debug!("{file} not found: its settings start at their defaults");
            None
        }
        Err(Damaged { why, kept }) => {
            manifest.held = kept.is_none();
            let now = match &kept {
                Some(kept) => format!("kept as {kept}"),
                None => "left where it is, and not saved to".to_string(),
            };
            error!("{file} could not be read: {now}. Its settings start at their defaults. {why}");
            world.write_message(SettingsTrouble::Damaged {
                file: file.clone(),
                why,
                kept,
            });
            None
        }
    };

    for Unread { field, why } in apply_settings_to_world(world, toml.as_ref(), manifest, types) {
        warn!(
            "{file}: `{field}` could not be read ({why}); it keeps the value it had, and the next \
             save writes that value over it"
        );
    }
}

/// A value the settings file has for a field that could not be applied to it: the field kept
/// the value it had. Loading reports each one, since the next save writes over what was there.
#[derive(Debug, PartialEq)]
struct Unread {
    /// Where the value is in the file: `group`, `group.field`, `group.key.field`, or `group.0`
    /// for a tuple struct's field.
    field: String,
    /// Why it could not be read: the deserializer's error, a type the registry lacks, a shape
    /// that is not the setting's (a value where a table goes), or a name no setting has.
    why: String,
}

/// Applies settings from a TOML table to the world's resources.
/// This is separated from file loading to enable testing without filesystem access.
///
/// For each resource type in the manifest, this function either:
/// - Updates an existing resource with values from the TOML, or
/// - Creates a new resource with default values merged with TOML values
///
/// Returns the values in the TOML that could not be applied (each field kept what it had),
/// including those whose name no setting of this file has.
fn apply_settings_to_world(
    world: &mut World,
    toml: Option<&toml::Table>,
    manifest: &SettingsFileManifest,
    types: &TypeRegistry,
) -> Vec<Unread> {
    let mut unread = toml
        .map(|toml| unclaimed(toml, manifest, types))
        .unwrap_or_default();
    for tid in manifest.resource_types.iter() {
        let ty = types.get(*tid).unwrap();
        let Some(reflect_settings_group) = ty.data::<ReflectSettingsGroup>() else {
            continue;
        };

        let settings_group = reflect_settings_group.settings_group_name;
        let settings_key = reflect_settings_group.settings_key_name;

        let reflect_component = ty.data::<ReflectComponent>().unwrap();
        let component_id = world.components().get_id(*tid);
        let res_entity = component_id.and_then(|cid| world.resource_entities().get(cid));

        if let Some(res_entity) = res_entity {
            // Resource already exists, so apply toml properties to it.
            let res_entity_mut = world.entity_mut(res_entity);
            let mut reflect = match reflect_component.reflect_mut(res_entity_mut) {
                Ok(reflect) => reflect,
                Err(error) => {
                    warn!(
                        "Cannot apply settings to `{}`: {error}",
                        ty.type_info().type_path()
                    );
                    continue;
                }
            };

            if let Some(toml) = toml
                && let Some(value) = toml.get(settings_group)
                && let Some((value, path)) = section(value, settings_group, settings_key)
            {
                let whole = settings_key.is_some();
                load_properties(value, &mut *reflect, types, &path, whole, &mut unread);
            }
        } else {
            // The resource does not exist, so create a default.
            let reflect_default = ty.data::<ReflectDefault>().unwrap();
            let mut default_value = reflect_default.default();
            let mut res_entity = world.spawn_empty();

            if let Some(toml) = toml
                && let Some(value) = toml.get(settings_group)
                && let Some((value, path)) = section(value, settings_group, settings_key)
            {
                let whole = settings_key.is_some();
                load_properties(value, &mut *default_value, types, &path, whole, &mut unread);
            }

            // Now add the new resource to the world.
            reflect_component.insert(&mut res_entity, default_value.as_partial_reflect(), types);
        }
    }
    // Resources sharing a section each see a section of the wrong shape: say it once.
    let mut said = Vec::new();
    unread.retain(|u| {
        let new = !said.contains(&(u.field.clone(), u.why.clone()));
        said.push((u.field.clone(), u.why.clone()));
        new
    });
    unread
}

/// The properties to apply to a resource out of its group's section, and where they are in the
/// file (`group` or `group.key`); none when the resource has a key the section does not hold
/// (nothing was saved for it, and it keeps what it has).
fn section<'a>(
    value: &'a toml::Value,
    group: &str,
    key: Option<&str>,
) -> Option<(&'a toml::Value, String)> {
    match key {
        // If there is a settings key, then we need to look one level deeper in the TOML to find
        // the actual properties to apply to the resource.
        Some(key) => Some((value.get(key)?, format!("{group}.{key}"))),
        // No settings key, so we can apply the whole section to the resource.
        None => Some((value, group.to_string())),
    }
}

/// The values in `toml` no setting of the file reads: a group no resource has, a name in a
/// group's section that is neither a field of its structs nor a resource's key, or a section
/// that is not a table where only keyed resources read it. A group that a resource reads whole
/// (a tuple struct or an enum without a key) is that resource's to judge.
fn unclaimed(
    toml: &toml::Table,
    manifest: &SettingsFileManifest,
    types: &TypeRegistry,
) -> Vec<Unread> {
    // Per group: the names its section may hold (none: read whole), and whether a struct reads
    // its fields there (and so reports a section that is not a table itself).
    let mut claims: HashMap<&str, (Option<Vec<&str>>, bool)> = HashMap::new();
    for tid in &manifest.resource_types {
        let Some(group) = types
            .get(*tid)
            .and_then(|ty| ty.data::<ReflectSettingsGroup>())
        else {
            continue;
        };
        let info = types.get(*tid).map(TypeRegistration::type_info);
        let (names, fields) = claims
            .entry(group.settings_group_name)
            .or_insert((Some(Vec::new()), false));
        match (group.settings_key_name, info) {
            (Some(key), _) => names.iter_mut().for_each(|n| n.push(key)),
            (None, Some(TypeInfo::Struct(st))) => {
                names
                    .iter_mut()
                    .for_each(|n| n.extend(st.field_names().iter().copied()));
                *fields = true;
            }
            (None, _) => *names = None,
        }
    }
    let mut unread = Vec::new();
    for (group, value) in toml {
        let Some((names, fields)) = claims.get(group.as_str()) else {
            unread.push(Unread {
                field: group.clone(),
                why: "no settings group of this file has this name".into(),
            });
            continue;
        };
        let Some(names) = names else { continue };
        match value.as_table() {
            Some(table) => unread.extend(
                table
                    .keys()
                    .filter(|k| !names.contains(&k.as_str()))
                    .map(|k| Unread {
                        field: format!("{group}.{k}"),
                        why: "no setting has this name".into(),
                    }),
            ),
            None if !fields => unread.push(Unread {
                field: group.clone(),
                why: format!("expected a table, found {}", value.type_str()),
            }),
            None => {}
        }
    }
    unread
}

fn is_option_type(type_info: &TypeInfo) -> bool {
    type_info.type_path_table().module_path() == Some("core::option")
        && type_info.type_path_table().ident() == Some("Option")
}

/// Applies `value`, the TOML at `path`, to `resource`, field by field. A field whose value cannot
/// be deserialized keeps what it had and goes in `unread`, and so does a value of the wrong
/// shape. When the table is the resource's `whole` (a keyed resource's own), a name in it that
/// is none of its fields goes there too; a shared section's names are checked by [`unclaimed`].
fn load_properties(
    value: &toml::Value,
    resource: &mut dyn PartialReflect,
    types: &TypeRegistry,
    path: &str,
    whole: bool,
    unread: &mut Vec<Unread>,
) {
    // The deserialized value, or what is wrong with it.
    let read = |field_type: Option<&TypeRegistration>,
                type_path: &str,
                toml_value: &toml::Value|
     -> Result<Box<dyn PartialReflect>, String> {
        let field_type =
            field_type.ok_or_else(|| format!("its type {type_path} is not registered"))?;
        TypedReflectDeserializer::new(field_type, types)
            .deserialize(toml_value.clone())
            .map_err(|e| e.to_string().trim().to_string())
    };
    let mut miss = |field: String, why: String| unread.push(Unread { field, why });
    let Some(tinfo) = resource.get_represented_type_info() else {
        return;
    };

    match tinfo {
        TypeInfo::Struct(stinfo) => {
            let Some(table) = value.as_table() else {
                miss(
                    path.to_string(),
                    format!("expected a table, found {}", value.type_str()),
                );
                return;
            };
            if whole {
                for name in table.keys().filter(|k| stinfo.field(k).is_none()) {
                    miss(format!("{path}.{name}"), "no setting has this name".into());
                }
            }
            if let ReflectMut::Struct(st_reflect) = resource.reflect_mut() {
                // Deserialize matching field names; the others are reported above.
                for (idx, name) in stinfo.field_names().iter().enumerate() {
                    if let Some(toml_field_value) = table.get(*name)
                        && let Some(field_info) = stinfo.field_at(idx)
                    {
                        let field_type = types.get(field_info.type_id());
                        let field = st_reflect.field_at_mut(idx).unwrap();
                        if let Some(field_type) = field_type
                            && is_option_type(field_type.type_info())
                            && toml_field_value
                                .as_table()
                                .is_some_and(toml::Table::is_empty)
                        {
                            let mut none = DynamicEnum::new_with_index(0, "None", ());
                            none.set_represented_type(Some(field_type.type_info()));
                            field.apply(none.as_partial_reflect());
                        } else {
                            match read(field_type, field_info.type_path(), toml_field_value) {
                                Ok(field_value) => field.apply(&*field_value),
                                Err(why) => miss(format!("{path}.{name}"), why),
                            }
                        }
                    }
                }
            }
        }
        TypeInfo::TupleStruct(tstinfo) => {
            if let ReflectMut::TupleStruct(tst_reflect) = resource.reflect_mut() {
                // tuple structs with length > 1 are always serialized as arrays
                if tst_reflect.field_len() > 1 {
                    let Some(array) = value.as_array() else {
                        miss(
                            path.to_string(),
                            format!("expected an array, found {}", value.type_str()),
                        );
                        return;
                    };
                    for (idx, toml_field_value) in array.iter().enumerate() {
                        let Some(field_info) = tstinfo.field_at(idx) else {
                            miss(
                                format!("{path}.{idx}"),
                                format!("there are {} fields", tst_reflect.field_len()),
                            );
                            continue;
                        };
                        let field_type = types.get(field_info.type_id());
                        match read(field_type, field_info.type_path(), toml_field_value) {
                            // Should be safe to unwrap here since we know the field exists (above).
                            Ok(field_value) => {
                                tst_reflect.field_mut(idx).unwrap().apply(&*field_value);
                            }
                            Err(why) => miss(format!("{path}.{idx}"), why),
                        }
                    }
                } else if tst_reflect.field_len() == 1
                    && let Some(field_info) = tstinfo.field_at(0)
                {
                    let field_type = types.get(field_info.type_id());
                    match read(field_type, field_info.type_path(), value) {
                        // Should be safe to unwrap here since we know the field exists (above).
                        Ok(field_value) => tst_reflect.field_mut(0).unwrap().apply(&*field_value),
                        Err(why) => miss(path.to_string(), why),
                    }
                }
            }
        }
        TypeInfo::Enum(einfo) => {
            if let ReflectMut::Enum(en_reflect) = resource.reflect_mut() {
                match read(types.get(einfo.type_id()), einfo.type_path(), value) {
                    Ok(variant_value) => en_reflect.apply(&*variant_value),
                    Err(why) => miss(path.to_string(), why),
                }
            }
        }
        // A list, map, set, array, tuple or opaque value is read whole, as the resource's type.
        _ => match read(types.get(tinfo.type_id()), tinfo.type_path(), value) {
            Ok(whole_value) => {
                if let Err(e) = resource.try_apply(&*whole_value) {
                    miss(path.to_string(), e.to_string());
                }
            }
            Err(why) => miss(path.to_string(), why),
        },
    }
}

fn handle_delayed_save(
    mut settings: ResMut<SettingsFileRegistry>,
    time: Res<Time<Real>>,
    mut commands: Commands,
) {
    settings.save_timer.tick(time.delta());
    if settings.save_timer.just_finished() {
        commands.queue(SaveSettings::IfChanged);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_ecs::{change_detection::Tick, schedule::Schedule};
    use bevy_reflect::Reflect;
    use bevy_time::Virtual;
    // Required to make proc macros work in bevy itself.
    extern crate self as bevy_settings;

    /// Test resource that uses default settings group name (derived from type name)
    #[derive(Resource, SettingsGroup, Reflect, Default)]
    #[reflect(Resource, SettingsGroup, Default)]
    struct CounterSettings {
        count: i32,
    }

    /// Test resource that shares the same settings group name as another resource
    #[derive(Resource, SettingsGroup, Reflect, Default)]
    #[reflect(Resource, SettingsGroup, Default)]
    #[settings_group(group = "counter_settings")]
    struct ExtraCounterSettings {
        enabled: bool,
    }

    #[derive(Resource, SettingsGroup, Reflect, Debug, Default, PartialEq)]
    #[reflect(Resource, SettingsGroup, Default)]
    #[settings_group(group = "counter_settings", key = "refresh_rate")]
    enum CounterRefreshRateSettings {
        #[default]
        Slow,
        Fast,
    }

    /// Test resource that uses a different settings file
    #[derive(Resource, SettingsGroup, Reflect, Default)]
    #[reflect(Resource, SettingsGroup, Default)]
    #[settings_group(file = "audio")]
    struct AudioSettings {
        volume: f32,
    }

    /// A tuple struct of two fields: saved as an array under its key, `pair_settings`.
    #[derive(Resource, SettingsGroup, Reflect, Default, Debug, PartialEq)]
    #[reflect(Resource, SettingsGroup, Default)]
    #[settings_group(group = "pair")]
    struct PairSettings(u32, u32);

    #[derive(Resource, SettingsGroup, Reflect, Default)]
    #[reflect(Resource, SettingsGroup, Default)]
    struct OptionalSettings {
        value: Option<u32>,
    }

    #[test]
    fn test_build_registry_single_struct_resource() {
        let mut types = TypeRegistry::default();
        types.register::<CounterSettings>();

        let registry = build_settings_registry("test_app", &types, Tick::new(0));

        assert_eq!(registry.files.len(), 1);
        assert!(registry.files.contains_key("settings"));

        let manifest = registry.files.get("settings").unwrap();
        assert_eq!(manifest.resource_types.len(), 1);
    }

    #[test]
    fn test_build_registry_single_enum_resource() {
        let mut types = TypeRegistry::default();
        types.register::<CounterRefreshRateSettings>();

        let registry = build_settings_registry("test_app", &types, Tick::new(0));

        assert_eq!(registry.files.len(), 1);
        assert!(registry.files.contains_key("settings"));

        let manifest = registry.files.get("settings").unwrap();
        assert_eq!(manifest.resource_types.len(), 1);
    }

    #[test]
    fn test_build_registry_merged_groups() {
        let mut types = TypeRegistry::default();
        types.register::<CounterSettings>();
        types.register::<ExtraCounterSettings>();

        let registry = build_settings_registry("test_app", &types, Tick::new(0));

        // Both resources should be in the same file
        assert_eq!(registry.files.len(), 1);
        assert!(registry.files.contains_key("settings"));

        let manifest = registry.files.get("settings").unwrap();
        // Both resources should be tracked
        assert_eq!(manifest.resource_types.len(), 2);
    }

    #[test]
    fn test_build_registry_separate_files() {
        let mut types = TypeRegistry::default();
        types.register::<CounterSettings>();
        types.register::<AudioSettings>();

        let registry = build_settings_registry("test_app", &types, Tick::new(0));

        // Resources should be in different files
        assert_eq!(registry.files.len(), 2);
        assert!(registry.files.contains_key("settings"));
        assert!(registry.files.contains_key("audio"));

        let settings_manifest = registry.files.get("settings").unwrap();
        assert_eq!(settings_manifest.resource_types.len(), 1);

        let audio_manifest = registry.files.get("audio").unwrap();
        assert_eq!(audio_manifest.resource_types.len(), 1);
    }

    #[test]
    fn test_resources_to_toml_merges_same_group() {
        let mut world = World::new();
        let mut types = TypeRegistry::default();
        types.register::<CounterSettings>();
        types.register::<ExtraCounterSettings>();
        types.register::<CounterRefreshRateSettings>();

        // Insert both resources
        world.insert_resource(CounterSettings { count: 42 });
        world.insert_resource(ExtraCounterSettings { enabled: true });
        world.insert_resource(CounterRefreshRateSettings::Fast);

        // Build a manifest with both resource types
        let manifest = SettingsFileManifest {
            last_save: Tick::new(0),
            resource_types: vec![
                TypeId::of::<CounterSettings>(),
                TypeId::of::<ExtraCounterSettings>(),
                TypeId::of::<CounterRefreshRateSettings>(),
            ],
            ..Default::default()
        };

        let table = resources_to_toml(&world, &types, &manifest);

        // Both resources should be merged into the same "counter_settings" section
        assert!(table.contains_key("counter_settings"));
        let counter_section = table.get("counter_settings").unwrap().as_table().unwrap();

        // Check that fields are present in the merged section
        assert_eq!(
            counter_section.get("count").unwrap().as_integer().unwrap(),
            42
        );
        assert!(counter_section.get("enabled").unwrap().as_bool().unwrap());
        assert_eq!(
            counter_section
                .get("refresh_rate")
                .unwrap()
                .as_str()
                .unwrap(),
            "Fast"
        );
    }

    #[test]
    fn test_round_trip_serialization() {
        #[derive(Resource, SettingsGroup, Reflect, PartialEq, Debug, Default)]
        #[reflect(Resource, SettingsGroup, Default)]
        struct SingleFieldTupleStruct(u8);

        #[derive(Reflect, PartialEq, Debug, Default)]
        #[reflect(Default)]
        struct NestedStruct {
            a: u8,
            b: u16,
        }

        #[derive(Resource, SettingsGroup, Reflect, PartialEq, Debug, Default)]
        #[reflect(Resource, SettingsGroup, Default)]
        struct MultiFieldTupleStruct(u8, NestedStruct);

        #[derive(Resource, SettingsGroup, Reflect, Default)]
        #[reflect(Resource, SettingsGroup, Default)]
        struct NewTypeSingleTupleStruct(SingleFieldTupleStruct);

        #[derive(Resource, SettingsGroup, Reflect, Default)]
        #[reflect(Resource, SettingsGroup, Default)]
        struct NewTypeMultiTupleStruct(SingleFieldTupleStruct, MultiFieldTupleStruct);

        #[derive(Resource, SettingsGroup, Reflect, PartialEq, Debug, Default)]
        #[reflect(Resource, SettingsGroup, Default)]
        enum EnumUnitVariant {
            #[default]
            A,
        }

        #[derive(Resource, SettingsGroup, Reflect, PartialEq, Debug)]
        #[reflect(Resource, SettingsGroup, Default)]
        enum EnumSingleTupleVariant {
            A(u8),
        }

        impl Default for EnumSingleTupleVariant {
            fn default() -> Self {
                EnumSingleTupleVariant::A(0)
            }
        }

        #[derive(Resource, SettingsGroup, Reflect, PartialEq, Debug)]
        #[reflect(Resource, SettingsGroup, Default)]
        enum EnumMultiTupleVariant {
            A(u16, u32),
        }

        impl Default for EnumMultiTupleVariant {
            fn default() -> Self {
                EnumMultiTupleVariant::A(0, 0)
            }
        }

        #[derive(Resource, SettingsGroup, Reflect, PartialEq, Debug)]
        #[reflect(Resource, SettingsGroup, Default)]
        enum EnumStructVariant {
            A { x: u8, y: u16 },
        }

        impl Default for EnumStructVariant {
            fn default() -> Self {
                EnumStructVariant::A { x: 0, y: 0 }
            }
        }

        #[derive(Resource, SettingsGroup, Reflect, PartialEq, Debug)]
        #[reflect(Resource, SettingsGroup, Default)]
        enum EnumSingleNewTypeVariant {
            A(SingleFieldTupleStruct),
        }

        impl Default for EnumSingleNewTypeVariant {
            fn default() -> Self {
                EnumSingleNewTypeVariant::A(SingleFieldTupleStruct(0))
            }
        }

        #[derive(Resource, SettingsGroup, Reflect, PartialEq, Debug)]
        #[reflect(Resource, SettingsGroup, Default)]
        enum EnumMultiNewTypeVariant {
            A(SingleFieldTupleStruct, MultiFieldTupleStruct),
        }

        impl Default for EnumMultiNewTypeVariant {
            fn default() -> Self {
                EnumMultiNewTypeVariant::A(
                    SingleFieldTupleStruct(0),
                    MultiFieldTupleStruct(0, NestedStruct { a: 0, b: 0 }),
                )
            }
        }

        let mut world = World::new();
        let mut types = TypeRegistry::default();

        types.register::<CounterSettings>();
        types.register::<ExtraCounterSettings>();
        types.register::<CounterRefreshRateSettings>();
        types.register::<SingleFieldTupleStruct>();
        types.register::<MultiFieldTupleStruct>();
        types.register::<NewTypeSingleTupleStruct>();
        types.register::<NewTypeMultiTupleStruct>();
        types.register::<EnumUnitVariant>();
        types.register::<EnumSingleTupleVariant>();
        types.register::<EnumMultiTupleVariant>();
        types.register::<EnumStructVariant>();
        types.register::<EnumSingleNewTypeVariant>();
        types.register::<EnumMultiNewTypeVariant>();

        // Insert resources with specific values
        world.insert_resource(CounterSettings { count: 123 });
        world.insert_resource(ExtraCounterSettings { enabled: false });
        world.insert_resource(CounterRefreshRateSettings::Fast);
        world.insert_resource(SingleFieldTupleStruct(1));
        world.insert_resource(MultiFieldTupleStruct(2, NestedStruct { a: 1, b: 2 }));
        world.insert_resource(NewTypeSingleTupleStruct(SingleFieldTupleStruct(1)));
        world.insert_resource(NewTypeMultiTupleStruct(
            SingleFieldTupleStruct(1),
            MultiFieldTupleStruct(2, NestedStruct { a: 1, b: 2 }),
        ));
        world.insert_resource(EnumUnitVariant::A);
        world.insert_resource(EnumSingleTupleVariant::A(1));
        world.insert_resource(EnumMultiTupleVariant::A(1, 2));
        world.insert_resource(EnumStructVariant::A { x: 1, y: 2 });
        world.insert_resource(EnumSingleNewTypeVariant::A(SingleFieldTupleStruct(1)));
        world.insert_resource(EnumMultiNewTypeVariant::A(
            SingleFieldTupleStruct(1),
            MultiFieldTupleStruct(2, NestedStruct { a: 1, b: 2 }),
        ));

        // Build a manifest with both resource types
        let manifest = SettingsFileManifest {
            last_save: Tick::new(0),
            resource_types: vec![
                TypeId::of::<CounterSettings>(),
                TypeId::of::<ExtraCounterSettings>(),
                TypeId::of::<CounterRefreshRateSettings>(),
                TypeId::of::<SingleFieldTupleStruct>(),
                TypeId::of::<MultiFieldTupleStruct>(),
                TypeId::of::<NewTypeSingleTupleStruct>(),
                TypeId::of::<NewTypeMultiTupleStruct>(),
                TypeId::of::<EnumUnitVariant>(),
                TypeId::of::<EnumSingleTupleVariant>(),
                TypeId::of::<EnumMultiTupleVariant>(),
                TypeId::of::<EnumStructVariant>(),
                TypeId::of::<EnumSingleNewTypeVariant>(),
                TypeId::of::<EnumMultiNewTypeVariant>(),
            ],
            ..Default::default()
        };

        // Serialize to TOML
        let table = resources_to_toml(&world, &types, &manifest);

        // Create a new world and apply the TOML
        let mut new_world = World::new();
        apply_settings_to_world(&mut new_world, Some(&table), &manifest, &types);

        // Verify resources were created with correct values
        let counter = new_world.get_resource::<CounterSettings>().unwrap();
        assert_eq!(counter.count, 123);

        let extra = new_world.get_resource::<ExtraCounterSettings>().unwrap();
        assert!(!extra.enabled);

        let refresh_rate = new_world
            .get_resource::<CounterRefreshRateSettings>()
            .unwrap();
        assert_eq!(*refresh_rate, CounterRefreshRateSettings::Fast);

        let single_field_tuple_struct = new_world.get_resource::<SingleFieldTupleStruct>().unwrap();
        assert_eq!(single_field_tuple_struct.0, 1);

        let multi_field_tuple_struct = new_world.get_resource::<MultiFieldTupleStruct>().unwrap();
        assert_eq!(multi_field_tuple_struct.0, 2);
        assert_eq!(multi_field_tuple_struct.1.a, 1);
        assert_eq!(multi_field_tuple_struct.1.b, 2);

        let new_type_single_tuple_struct = new_world
            .get_resource::<NewTypeSingleTupleStruct>()
            .unwrap();
        assert_eq!(new_type_single_tuple_struct.0 .0, 1);

        let new_type_multi_tuple_struct =
            new_world.get_resource::<NewTypeMultiTupleStruct>().unwrap();
        assert_eq!(new_type_multi_tuple_struct.0 .0, 1);
        assert_eq!(new_type_multi_tuple_struct.1 .0, 2);
        assert_eq!(new_type_multi_tuple_struct.1 .1.a, 1);
        assert_eq!(new_type_multi_tuple_struct.1 .1.b, 2);

        let enum_unit_variant = new_world.get_resource::<EnumUnitVariant>().unwrap();
        assert_eq!(*enum_unit_variant, EnumUnitVariant::A);

        let enum_single_tuple_variant = new_world.get_resource::<EnumSingleTupleVariant>().unwrap();
        assert_eq!(*enum_single_tuple_variant, EnumSingleTupleVariant::A(1));

        let enum_multi_tuple_variant = new_world.get_resource::<EnumMultiTupleVariant>().unwrap();
        assert_eq!(*enum_multi_tuple_variant, EnumMultiTupleVariant::A(1, 2));

        let enum_struct_variant = new_world.get_resource::<EnumStructVariant>().unwrap();
        assert_eq!(*enum_struct_variant, EnumStructVariant::A { x: 1, y: 2 });

        let enum_single_new_type_variant = new_world
            .get_resource::<EnumSingleNewTypeVariant>()
            .unwrap();
        assert_eq!(
            *enum_single_new_type_variant,
            EnumSingleNewTypeVariant::A(SingleFieldTupleStruct(1))
        );

        let enum_multi_new_type_variant =
            new_world.get_resource::<EnumMultiNewTypeVariant>().unwrap();
        assert_eq!(
            *enum_multi_new_type_variant,
            EnumMultiNewTypeVariant::A(
                SingleFieldTupleStruct(1),
                MultiFieldTupleStruct(2, NestedStruct { a: 1, b: 2 })
            )
        );
    }

    #[test]
    fn test_round_trip_with_existing_resources() {
        let mut world = World::new();
        let mut types = TypeRegistry::default();
        types.register::<CounterSettings>();
        types.register::<CounterRefreshRateSettings>();

        // Insert resource with initial values
        world.insert_resource(CounterSettings { count: 100 });
        world.insert_resource(CounterRefreshRateSettings::Fast);

        let manifest = SettingsFileManifest {
            last_save: Tick::new(0),
            resource_types: vec![
                TypeId::of::<CounterSettings>(),
                TypeId::of::<CounterRefreshRateSettings>(),
            ],
            ..Default::default()
        };

        // Serialize
        let table = resources_to_toml(&world, &types, &manifest);

        // Modify the resource
        world.resource_mut::<CounterSettings>().count = 999;
        *world.resource_mut::<CounterRefreshRateSettings>() = CounterRefreshRateSettings::Slow;

        // Apply TOML (should restore the original value)
        apply_settings_to_world(&mut world, Some(&table), &manifest, &types);

        let counter = world.get_resource::<CounterSettings>().unwrap();
        assert_eq!(counter.count, 100);
        let refresh_rate = world.get_resource::<CounterRefreshRateSettings>().unwrap();
        assert_eq!(*refresh_rate, CounterRefreshRateSettings::Fast);
    }

    #[test]
    fn test_partial_toml_preserves_missing_fields() {
        let mut world = World::new();
        let mut types = TypeRegistry::default();
        types.register::<CounterSettings>();
        types.register::<ExtraCounterSettings>();
        types.register::<CounterRefreshRateSettings>();

        // Insert resources with specific values
        world.insert_resource(CounterSettings { count: 50 });
        world.insert_resource(ExtraCounterSettings { enabled: true });
        world.insert_resource(CounterRefreshRateSettings::Fast);

        // Create a TOML table that only contains one field from one resource
        let mut table = toml::Table::new();
        let mut counter_section = toml::Table::new();
        counter_section.insert("count".to_string(), toml::Value::Integer(999));
        table.insert(
            "counter_settings".to_string(),
            toml::Value::Table(counter_section),
        );
        // Note: "enabled" field is missing from the TOML

        let manifest = SettingsFileManifest {
            last_save: Tick::new(0),
            resource_types: vec![
                TypeId::of::<CounterSettings>(),
                TypeId::of::<ExtraCounterSettings>(),
                TypeId::of::<CounterRefreshRateSettings>(),
            ],
            ..Default::default()
        };

        // Apply the partial TOML
        apply_settings_to_world(&mut world, Some(&table), &manifest, &types);

        // Verify count was updated
        let counter = world.get_resource::<CounterSettings>().unwrap();
        assert_eq!(counter.count, 999);

        // Verify enabled was preserved (not overwritten with default false)
        let extra = world.get_resource::<ExtraCounterSettings>().unwrap();
        assert!(extra.enabled);

        // Verify refresh_rate was preserved
        let refresh_rate = world.get_resource::<CounterRefreshRateSettings>().unwrap();
        assert_eq!(*refresh_rate, CounterRefreshRateSettings::Fast);
    }

    /// A value that does not read is reported by where it is, and its field keeps what it had,
    /// while the fields beside it that do read are applied.
    #[test]
    fn test_unreadable_values_are_reported_and_keep_their_field() {
        let mut world = World::new();
        let mut types = TypeRegistry::default();
        types.register::<CounterSettings>();
        types.register::<ExtraCounterSettings>();
        types.register::<CounterRefreshRateSettings>();

        world.insert_resource(CounterSettings { count: 50 });
        world.insert_resource(ExtraCounterSettings { enabled: false });
        world.insert_resource(CounterRefreshRateSettings::Fast);

        let table: toml::Table = toml::from_str(
            r#"
            [counter_settings]
            count = "lots"
            enabled = true
            refresh_rate = "Sometimes"
            "#,
        )
        .unwrap();
        let manifest = SettingsFileManifest {
            last_save: Tick::new(0),
            resource_types: vec![
                TypeId::of::<CounterSettings>(),
                TypeId::of::<ExtraCounterSettings>(),
                TypeId::of::<CounterRefreshRateSettings>(),
            ],
            ..Default::default()
        };

        let unread = apply_settings_to_world(&mut world, Some(&table), &manifest, &types);

        let fields: Vec<&str> = unread.iter().map(|u| u.field.as_str()).collect();
        assert_eq!(
            fields,
            ["counter_settings.count", "counter_settings.refresh_rate"],
            "{unread:?}"
        );
        assert!(unread.iter().all(|u| !u.why.is_empty()), "{unread:?}");
        assert_eq!(world.resource::<CounterSettings>().count, 50);
        assert!(world.resource::<ExtraCounterSettings>().enabled);
        assert_eq!(
            *world.resource::<CounterRefreshRateSettings>(),
            CounterRefreshRateSettings::Fast
        );
    }

    /// The three counter resources share `counter_settings`; the enum's is under its key.
    fn counter_manifest(types: &mut TypeRegistry) -> SettingsFileManifest {
        types.register::<CounterSettings>();
        types.register::<ExtraCounterSettings>();
        types.register::<CounterRefreshRateSettings>();
        types.register::<PairSettings>();
        SettingsFileManifest {
            last_save: Tick::new(0),
            resource_types: vec![
                TypeId::of::<CounterSettings>(),
                TypeId::of::<ExtraCounterSettings>(),
                TypeId::of::<CounterRefreshRateSettings>(),
                TypeId::of::<PairSettings>(),
            ],
            ..Default::default()
        }
    }

    /// A shared section that lacks one keyed resource's key is nothing to report: nothing was
    /// saved for it, and it keeps what it has (it is not read from its siblings' fields).
    #[test]
    fn test_missing_key_in_shared_group_is_not_reported() {
        let mut world = World::new();
        let mut types = TypeRegistry::default();
        let manifest = counter_manifest(&mut types);
        world.insert_resource(CounterRefreshRateSettings::Fast);
        let table: toml::Table =
            toml::from_str("[counter_settings]\ncount = 7\nenabled = true").unwrap();

        let unread = apply_settings_to_world(&mut world, Some(&table), &manifest, &types);

        assert_eq!(unread, [], "{unread:?}");
        assert_eq!(world.resource::<CounterSettings>().count, 7);
        assert_eq!(
            *world.resource::<CounterRefreshRateSettings>(),
            CounterRefreshRateSettings::Fast
        );
    }

    /// A name no setting has (a renamed or removed field, a gone group) is reported, and so is
    /// a value of the wrong shape: a section that is no table, a pair that is no array.
    #[test]
    fn test_unknown_names_and_wrong_shapes_are_reported() {
        let mut types = TypeRegistry::default();
        let manifest = counter_manifest(&mut types);
        let unread_of = |toml: &str| {
            let mut world = World::new();
            let table: toml::Table = toml::from_str(toml).unwrap();
            apply_settings_to_world(&mut world, Some(&table), &manifest, &types)
                .into_iter()
                .map(|u| u.field)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            unread_of("[counter_settings]\ncount = 7\ncounts = 8\n[gone]\nx = 1"),
            ["counter_settings.counts", "gone"]
        );
        assert_eq!(unread_of("counter_settings = 5"), ["counter_settings"]);
        // A tuple struct is saved under its key, `pair.pair_settings`.
        assert_eq!(unread_of("pair = 5"), ["pair"]);
        assert_eq!(
            unread_of("[pair]\npair_settings = 5"),
            ["pair.pair_settings"]
        );
        assert_eq!(
            unread_of("[pair]\npair_settings = [1, 2, 3]"),
            ["pair.pair_settings.2"]
        );
        assert_eq!(
            unread_of("[pair]\npair_settings = [1, 2]"),
            Vec::<String>::new()
        );
    }

    /// A field whose type the registry does not have is reported, not skipped in silence.
    #[test]
    fn test_unregistered_field_type_is_reported() {
        let mut world = World::new();
        let mut types = TypeRegistry::default();
        types.register::<CounterSettings>();
        // `i32` comes with the registry's defaults; take it away.
        types = {
            let mut bare = TypeRegistry::empty();
            bare.add_registration(types.get(TypeId::of::<CounterSettings>()).unwrap().clone());
            bare
        };
        world.insert_resource(CounterSettings { count: 50 });
        let table: toml::Table = toml::from_str("[counter_settings]\ncount = 7").unwrap();
        let manifest = SettingsFileManifest {
            last_save: Tick::new(0),
            resource_types: vec![TypeId::of::<CounterSettings>()],
            ..Default::default()
        };

        let unread = apply_settings_to_world(&mut world, Some(&table), &manifest, &types);

        assert_eq!(unread.len(), 1, "{unread:?}");
        assert_eq!(unread[0].field, "counter_settings.count");
        assert!(unread[0].why.contains("not registered"), "{unread:?}");
        assert_eq!(world.resource::<CounterSettings>().count, 50);
    }

    #[test]
    fn test_handle_delayed_save_ticks_with_real_time_while_paused() {
        let mut world = World::new();
        world.insert_resource(Time::<Real>::default());
        world.insert_resource(Time::<Virtual>::default());
        // Virtual time is paused, so the delayed save timer must use real time.
        world.resource_mut::<Time<Virtual>>().pause();

        // SettingsFileRegistry with a delayed save timer
        world.insert_resource(SettingsFileRegistry {
            store: SettingsStore::new("test_app"),
            files: HashMap::new(),
            save_timer: {
                let mut timer = Timer::new(Duration::from_millis(500), TimerMode::Once);
                timer.unpause();
                timer
            },
            read_only: false,
        });

        // Simulate real time advancing
        world
            .resource_mut::<Time<Real>>()
            .advance_by(Duration::from_millis(600));

        let mut schedule = Schedule::default();
        schedule.add_systems(handle_delayed_save);
        schedule.run(&mut world);

        let registry = world.resource::<SettingsFileRegistry>();
        assert!(registry.save_timer.just_finished());
    }

    #[test]
    fn test_none_value_apply_settings() {
        let mut world = World::new();
        let mut other_world = World::new();
        let mut types = TypeRegistry::default();

        types.register::<OptionalSettings>();

        let manifest = SettingsFileManifest {
            last_save: Tick::new(0),
            resource_types: vec![TypeId::of::<OptionalSettings>()],
            ..Default::default()
        };

        world.insert_resource(OptionalSettings { value: None });
        let table = resources_to_toml(&world, &types, &manifest);

        other_world.insert_resource(OptionalSettings { value: Some(12) });
        apply_settings_to_world(&mut other_world, Some(&table), &manifest, &types);

        let settings = other_world.get_resource::<OptionalSettings>().unwrap();
        assert_eq!(settings.value, None);
    }

    /// An app whose counter is saved in `dir`, after its first frame.
    #[cfg(target_os = "linux")]
    fn counter_app(dir: &store_fs::tests::Dir, read_only: bool) -> App {
        let mut app = App::new();
        app.add_plugins(bevy_app::TaskPoolPlugin::default());
        app.insert_resource(Time::<Real>::default());
        app.add_message::<SettingsTrouble>();
        app.insert_resource(CounterSettings { count: 7 });
        app.register_type::<CounterSettings>();
        let types = app.world().resource::<AppTypeRegistry>().clone();
        let mut registry = build_settings_registry("test_app", &types.read(), Tick::new(0));
        registry.store = dir.store();
        registry.read_only = read_only;
        let world = app.world_mut();
        for (filename, manifest) in registry.files.iter_mut() {
            let types = types.read();
            load_settings_file(
                world,
                &registry.store,
                filename,
                manifest,
                &types,
                read_only,
            );
        }
        app.insert_resource(registry);
        app.add_systems(PostUpdate, (finish_saves, handle_delayed_save).chain());
        app.update();
        app
    }

    /// What the app was told since the last call.
    #[cfg(target_os = "linux")]
    fn told(app: &mut App) -> Vec<SettingsTrouble> {
        app.world_mut()
            .resource_mut::<bevy_ecs::message::Messages<SettingsTrouble>>()
            .drain()
            .collect()
    }

    /// A frame `secs` later, with whatever is being written then written.
    #[cfg(target_os = "linux")]
    fn frame(app: &mut App, secs: u64) {
        while app
            .world()
            .resource::<SettingsFileRegistry>()
            .files
            .values()
            .any(|m| m.writing.0.as_ref().is_some_and(|task| !task.is_finished()))
        {
            std::thread::yield_now();
        }
        app.world_mut()
            .resource_mut::<Time<Real>>()
            .advance_by(Duration::from_secs(secs));
        app.update();
    }

    /// A save there was no room for is told once, and made as soon as there is room again, though
    /// nothing has changed since.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_save_that_failed_is_told_once_and_tried_again() {
        let dir = store_fs::tests::Dir::new("again");
        let mut app = counter_app(&dir, false);
        SaveSettingsSync::Always.apply(app.world_mut());
        assert_eq!(told(&mut app), []);

        let full = || {
            let _ = std::fs::remove_file(dir.unfinished("settings"));
            std::os::unix::fs::symlink("/dev/full", dir.unfinished("settings")).unwrap();
        };
        full();
        app.insert_resource(CounterSettings { count: 8 });
        SaveSettings::IfChanged.apply(app.world_mut());
        frame(&mut app, 0);
        assert!(matches!(
            told(&mut app)[..],
            [SettingsTrouble::NotSaved { .. }]
        ));
        assert_eq!(dir.store().load("settings", true), Ok(Some(count(7))));

        // Still no room: tried, and not told again.
        full();
        frame(&mut app, TRY_AGAIN.as_secs());
        frame(&mut app, 0);
        assert!(std::fs::symlink_metadata(dir.unfinished("settings")).is_err());
        assert_eq!(told(&mut app), []);

        frame(&mut app, TRY_AGAIN.as_secs());
        frame(&mut app, 0);
        assert_eq!(dir.store().load("settings", true), Ok(Some(count(8))));
    }

    #[cfg(target_os = "linux")]
    fn count(count: i64) -> toml::Table {
        toml::from_str(&format!("[counter_settings]\ncount = {count}")).unwrap()
    }

    /// The app is told of a file that could not be read, and where it is now.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_damaged_file_is_told() {
        let dir = store_fs::tests::Dir::new("told");
        std::fs::write(dir.0.join("settings.toml"), "[counter_settings").unwrap();
        let mut app = counter_app(&dir, false);
        let told = told(&mut app);
        let [SettingsTrouble::Damaged { kept, .. }] = &told[..] else {
            panic!("{told:?}");
        };
        let bad = dir.0.join("settings.toml.bad");
        assert_eq!(kept.as_deref(), bad.to_str());
        assert_eq!(app.world().resource::<CounterSettings>().count, 7);
    }

    /// Read only: what the files say is loaded, and neither a save nor a damaged file touches them.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_read_only_app_leaves_the_files_alone() {
        let dir = store_fs::tests::Dir::new("read-only");
        let file = dir.0.join("settings.toml");
        for text in ["[counter_settings]\ncount = 3\n", "[counter_settings"] {
            std::fs::write(&file, text).unwrap();
            let mut app = counter_app(&dir, true);
            app.insert_resource(CounterSettings { count: 8 });
            SaveSettings::Always.apply(app.world_mut());
            SaveSettingsSync::Always.apply(app.world_mut());
            drop(app);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
            assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
        }
    }

    /// A save under way when the app ends is on the disk after it, and so is one asked for while
    /// it was: the last value wins.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_save_under_way_is_seen_through() {
        let dir = store_fs::tests::Dir::new("through");
        let mut app = counter_app(&dir, false);
        for n in 8..40 {
            app.insert_resource(CounterSettings { count: n });
            SaveSettings::IfChanged.apply(app.world_mut());
        }
        SaveSettingsSync::IfChanged.apply(app.world_mut());
        assert_eq!(dir.store().load("settings", true), Ok(Some(count(39))));

        SaveSettings::Always.apply(app.world_mut());
        app.insert_resource(CounterSettings { count: 40 });
        SaveSettingsSync::IfChanged.apply(app.world_mut());
        SaveSettings::Always.apply(app.world_mut());
        drop(app);
        assert_eq!(dir.store().load("settings", true), Ok(Some(count(40))));
    }
}
